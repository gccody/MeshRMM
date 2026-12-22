//! What each restart cause, and a pause, asks of the screen streamer.
use std::sync::atomic::{AtomicUsize, Ordering};

use meshrmm_protocol::EncodedFrame;

use super::*;
use crate::remote::connection_approval::ANSWER_LOCK;
use crate::remote::connection_approval::Decision;
use crate::remote::connection_approval::desktops::Owner;
use crate::remote::platform::ScreenInput;
use meshrmm_protocol::QualityPreset;

/// A streamer that records the calls the capture control makes. Each start
/// publishes the new stream's keyframe and the delta after it, as an
/// encoder does.
struct Recorder {
    calls: Arc<Mutex<Vec<&'static str>>>,
    codec: Codec,
    chroma: ChromaMode,
    /// The displays to offer once, as a session list change does.
    catalog: Option<Vec<Display>>,
    /// How many of the next starts fail, as on a desktop that is changing.
    failing_starts: Arc<AtomicUsize>,
    encoding: EncodeTarget,
    /// The desktops the session may show only once their users accept it.
    computer: Option<Arc<Computer>>,
    shown: Option<DisplayId>,
}

/// A computer whose console and Remote Desktop session are two users'.
struct Computer {
    consent: Arc<Consent>,
    /// Each display's desktop.
    desktops: Mutex<Vec<(DisplayId, Desktop)>>,
}

impl Computer {
    fn desktop(&self, id: DisplayId) -> Option<Desktop> {
        self.desktops
            .lock()
            .unwrap()
            .iter()
            .find(|(display, _)| *display == id)
            .map(|(_, desktop)| desktop.clone())
    }

    fn sign_in(&self, id: DisplayId, name: &str) {
        for (display, desktop) in self.desktops.lock().unwrap().iter_mut() {
            if *display == id {
                desktop.owner = Some(owner(name));
            }
        }
    }

    fn accepted(&self, id: DisplayId) -> anyhow::Result<()> {
        let desktop = self.desktop(id).expect("a desktop of the computer");
        if self.consent.allows(desktop.owner.as_ref()) {
            return Ok(());
        }
        Err(NotAccepted(desktop).into())
    }
}

impl Recorder {
    fn new(calls: &Arc<Mutex<Vec<&'static str>>>, profile: VideoProfile) -> Self {
        Self {
            calls: Arc::clone(calls),
            codec: profile.codec,
            chroma: profile.chroma,
            catalog: None,
            failing_starts: Arc::default(),
            encoding: EncodeTarget {
                bits_per_second: 8_000_000,
                frames_per_second: 30,
                scale_percent: crate::remote::bitrate::FULL_SCALE,
            },
            computer: None,
            shown: None,
        }
    }

    fn record(&self, call: &'static str) {
        self.calls.lock().unwrap().push(call);
    }
}

fn display() -> Display {
    Display {
        session: meshrmm_protocol::DesktopSession::Console,
        id: DisplayId(1),
        name: "Display".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        primary: true,
    }
}

fn rdp_display() -> Display {
    Display {
        session: DesktopSession::Rdp {
            id: 6,
            user: "bob".into(),
        },
        id: DisplayId(0x8000_0600),
        ..display()
    }
}

fn format(codec: Codec, chroma: ChromaMode) -> VideoFormat {
    VideoFormat {
        width: 1920,
        height: 1080,
        source_width: 1920,
        source_height: 1080,
        frames_per_second: 30,
        codec,
        pixel_format: match chroma {
            ChromaMode::Yuv420 => meshrmm_protocol::PixelFormat::Nv12,
            ChromaMode::Yuv444 => meshrmm_protocol::PixelFormat::Ayuv,
        },
        bitrate_bits_per_second: 8_000_000,
    }
}

fn frame(stream_id: VideoStreamId, frame_id: u64, keyframe: bool) -> EncodedFrame {
    EncodedFrame {
        stream_id,
        frame_id,
        capture_timestamp_us: 1,
        encode_complete_timestamp_us: 2,
        send_timestamp_us: 0,
        keyframe,
        data: vec![0; 8].into(),
    }
}

impl ScreenStreamer for Recorder {
    fn access(&mut self, display_id: DisplayId) -> Access {
        let Some(computer) = &self.computer else {
            return Access::Allowed;
        };
        let Some(desktop) = computer.desktop(display_id) else {
            return Access::Gone;
        };
        match computer.consent.standing(desktop.owner.as_ref().unwrap()) {
            Standing::Allowed => Access::Allowed,
            Standing::Ask => Access::Ask(desktop),
            Standing::Refused(answer) => Access::Refused(answer),
        }
    }
    fn start(
        &mut self,
        display_id: Option<DisplayId>,
        stream_id: VideoStreamId,
        slot: Arc<LatestFrameSlot>,
    ) -> anyhow::Result<StartedScreen> {
        self.record("start");
        let failing = self.failing_starts.load(Ordering::Acquire);
        if failing > 0 {
            self.failing_starts.store(failing - 1, Ordering::Release);
            anyhow::bail!("the desktop is changing");
        }
        let id = display_id.unwrap_or(DisplayId(1));
        self.shown = None;
        if let Some(computer) = &self.computer {
            computer.accepted(id)?;
        }
        self.shown = Some(id);
        let active_display = if id == rdp_display().id {
            rdp_display()
        } else {
            display()
        };
        slot.publish(frame(stream_id, 1, true));
        slot.publish(frame(stream_id, 2, false));
        Ok(StartedScreen {
            displays: vec![display(), rdp_display()],
            active_display,
            format: VideoFormat {
                frames_per_second: self.encoding.frames_per_second as u16,
                bitrate_bits_per_second: self.encoding.bits_per_second,
                ..format(self.codec, self.chroma)
            },
        })
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        self.record("stop");
        Ok(())
    }
    fn end_stream(&mut self) -> anyhow::Result<()> {
        self.record("end_stream");
        Ok(())
    }
    fn pause(&mut self) -> anyhow::Result<()> {
        self.record("pause");
        Ok(())
    }
    fn take_display_catalog(&mut self) -> Option<Vec<Display>> {
        self.catalog.take()
    }
    fn poll_ended(&mut self) -> Option<anyhow::Result<()>> {
        let ended = self.computer.as_ref()?.accepted(self.shown?).err()?;
        self.shown = None;
        Some(Err(ended))
    }
    fn request_keyframe(&self) -> anyhow::Result<()> {
        self.record("request_keyframe");
        Ok(())
    }
    fn set_encoding(&mut self, target: EncodeTarget) {
        self.encoding = target;
    }
    fn set_adaptive_bitrate(&mut self, _bits_per_second: u32) -> anyhow::Result<()> {
        self.record("set_adaptive_bitrate");
        Ok(())
    }
    fn set_codec(&mut self, codec: Codec) {
        self.codec = codec;
    }
    fn set_chroma(&mut self, chroma: ChromaMode) {
        self.chroma = chroma;
    }
    fn set_cursor_capture(&mut self, _enabled: bool) -> anyhow::Result<bool> {
        // As the console's Windows.Graphics.Capture does, which restarts
        // capture for it.
        Ok(true)
    }
    fn set_display_border(&mut self, _enabled: bool) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_headless_resolution(&mut self, _resolution: HeadlessResolution) -> bool {
        false
    }
    fn input_controller(&self) -> Arc<dyn ScreenInput> {
        unreachable!("capture control never asks for input")
    }
}

const H265_420: VideoProfile = VideoProfile {
    codec: Codec::H265,
    chroma: ChromaMode::Yuv420,
};

/// Capture control streaming `profile` from `streamer` on stream
/// `stream_id`, as the viewer chose it. The control channel is closed, so
/// each configuration it sends fails to send.
fn control(
    streamer: Recorder,
    profile: VideoProfile,
    selection: ProfileSelection,
    stream_id: VideoStreamId,
) -> CaptureControl {
    let format = format(profile.codec, profile.chroma);
    let configured = running_target(format);
    let plan = RatePlan::new(
        VideoQuality::default(),
        (format.width, format.height),
        configured.frames_per_second,
        configured.bits_per_second,
    );
    CaptureControl {
        offer: Offer { background: true },
        consent: None,
        asking: None,
        held: false,
        told_refused: None,
        streamer: Arc::new(Mutex::new(Box::new(streamer))),
        slot: Arc::new(LatestFrameSlot::default()),
        control_channel: Arc::new(RTCDataChannel::default()),
        encoder_status: Arc::default(),
        stream_id,
        displays: vec![display()],
        active_display: display(),
        format,
        configured,
        quality: VideoQuality::default(),
        target: plan.target(None),
        plan,
        network: None,
        running_bitrate: format.bitrate_bits_per_second,
        frame_rate_cap: None,
        active_profile: profile,
        selection,
        capture_cursor: true,
        recording: false,
        viewer_controls_input: false,
        capture_running: true,
        capture_unavailable_since: None,
        capture_retry_after: std::time::Instant::now(),
        paused: false,
        video_pause: Arc::new(tokio::sync::watch::Sender::new(VideoPause::default())),
    }
}

/// A selection of H.265 and H.264 at both chromas, at Auto 4:2:0.
fn negotiated() -> ProfileSelection {
    let mut selection = ProfileSelection::new(H265_420);
    selection.negotiate(
        vec![
            H265_420,
            VideoProfile {
                codec: Codec::H265,
                chroma: ChromaMode::Yuv444,
            },
            VideoProfile {
                codec: Codec::H264,
                chroma: ChromaMode::Yuv444,
            },
        ],
        VideoQuality::default(),
        ChromaMode::Yuv420,
    );
    selection
}

#[tokio::test(flavor = "current_thread")]
async fn encoder_restarts_end_the_stream_and_never_stop_capture() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut capture = control(
        Recorder::new(&calls, H265_420),
        H265_420,
        negotiated(),
        VideoStreamId(1),
    );
    // A congestion step, a quality and a chroma choice, and a profile the
    // viewer could not present. The test's control channel is closed, so
    // the configuration sent after each restart fails to send.
    let causes = [
        ControlCommand::Restart(EncodeTarget {
            bits_per_second: 2_000_000,
            frames_per_second: 30,
            scale_percent: crate::remote::bitrate::FULL_SCALE,
        }),
        ControlCommand::Quality(VideoQuality {
            preset: QualityPreset::Sharp,
            bandwidth_limit_bits_per_second: None,
        }),
        ControlCommand::Chroma(ChromaMode::Yuv444),
        ControlCommand::VideoProfileRejected {
            profile: VideoProfile {
                codec: Codec::H265,
                chroma: ChromaMode::Yuv444,
            },
            reason: "no decoder".into(),
        },
    ];
    for (restarts, cause) in causes.into_iter().enumerate() {
        let _ = capture.apply(cause).await;
        assert_eq!(capture.stream_id, VideoStreamId(restarts as u32 + 2));
    }
    assert_eq!(
        *calls.lock().unwrap(),
        ["end_stream", "start"].repeat(4),
        "every restart ends the stream and starts the next; none stops capture"
    );
}

#[test]
fn a_changed_display_list_is_offered_without_touching_the_stream() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let rdp = rdp_display();
    let streamer = Recorder {
        catalog: Some(vec![display(), rdp.clone()]),
        ..Recorder::new(&calls, H265_420)
    };
    let mut capture = control(
        streamer,
        H265_420,
        ProfileSelection::new(H265_420),
        VideoStreamId(3),
    );

    let message = capture.take_catalog().unwrap();
    assert_eq!(
        message,
        Some(SessionMessage::DisplayCatalog {
            displays: vec![display(), rdp.clone()]
        })
    );
    // The viewer can now choose Bob's display, and the stream, its display
    // and its encoder are as they were.
    assert_eq!(capture.displays, vec![display(), rdp]);
    assert_eq!(capture.stream_id, VideoStreamId(3));
    assert_eq!(capture.active_display, display());
    assert!(capture.capture_running);
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(capture.take_catalog().unwrap(), None);
}

/// Lets capture control's desktop check run now, as its timer does.
async fn check_desktop(capture: &mut CaptureControl) {
    capture.capture_retry_after = std::time::Instant::now();
    let _ = capture.poll_desktop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_paused_stream_captures_and_sends_nothing_until_the_viewer_shows_it() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut capture = control(
        Recorder::new(&calls, H265_420),
        H265_420,
        negotiated(),
        VideoStreamId(1),
    );
    let pause = capture.video_pause.subscribe();
    // A delta of the running stream waits to be sent.
    capture.slot.publish(frame(VideoStreamId(1), 7, false));

    capture
        .apply(ControlCommand::VideoPaused(true))
        .await
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), ["pause"]);
    assert_eq!(
        capture.slot.len(),
        0,
        "nothing of the paused stream goes out"
    );
    assert!(!capture.capture_running);
    assert_eq!(
        *pause.borrow(),
        VideoPause {
            paused: true,
            pauses: 1
        }
    );

    // Neither the viewer's or the sender's keyframe requests, nor the rate
    // feedback, nor what would restart the stream, nor the desktop checks
    // touch capture while it is paused; a second pause changes nothing.
    for command in [
        ControlCommand::VideoPaused(true),
        ControlCommand::Keyframe,
        ControlCommand::Bitrate(2_000_000),
        ControlCommand::Restart(EncodeTarget {
            bits_per_second: 2_000_000,
            frames_per_second: 30,
            scale_percent: crate::remote::bitrate::FULL_SCALE,
        }),
        ControlCommand::Quality(VideoQuality {
            preset: QualityPreset::Sharp,
            bandwidth_limit_bits_per_second: None,
        }),
        ControlCommand::Chroma(ChromaMode::Yuv444),
        ControlCommand::CursorCapture(false),
        ControlCommand::SelectDisplay(DisplayId(1)),
    ] {
        capture.apply(command).await.unwrap();
        check_desktop(&mut capture).await;
    }
    assert_eq!(*calls.lock().unwrap(), ["pause"]);
    assert_eq!(capture.slot.len(), 0);
    assert_eq!(pause.borrow().pauses, 1);

    // Showing the video starts the next stream at once, with what was
    // chosen meanwhile, and its keyframe is the first frame to send.
    let _ = capture.apply(ControlCommand::VideoPaused(false)).await;
    assert_eq!(*calls.lock().unwrap(), ["pause", "start"]);
    assert!(capture.capture_running);
    assert!(!pause.borrow().paused);
    assert_eq!(
        capture.active_profile,
        VideoProfile {
            codec: Codec::H265,
            chroma: ChromaMode::Yuv444,
        }
    );
    let first = capture.slot.next().await;
    assert!(first.keyframe);
    assert_eq!(first.stream_id, VideoStreamId(2));
    assert_eq!(capture.stream_id, VideoStreamId(2));
}

#[tokio::test(flavor = "current_thread")]
async fn a_pause_while_capture_restarts_holds_until_the_viewer_shows_the_video() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let streamer = Recorder::new(&calls, H265_420);
    let failing_starts = Arc::clone(&streamer.failing_starts);
    let mut capture = control(streamer, H265_420, negotiated(), VideoStreamId(1));

    // A congestion step whose encoder does not start: capture waits for the
    // desktop check to start it again.
    failing_starts.store(1, Ordering::Release);
    capture
        .apply(ControlCommand::Restart(EncodeTarget {
            bits_per_second: 2_000_000,
            frames_per_second: 30,
            scale_percent: crate::remote::bitrate::FULL_SCALE,
        }))
        .await
        .unwrap();
    assert!(!capture.capture_running);
    capture
        .apply(ControlCommand::VideoPaused(true))
        .await
        .unwrap();
    for _ in 0..5 {
        check_desktop(&mut capture).await;
    }
    assert_eq!(
        *calls.lock().unwrap(),
        ["end_stream", "start", "pause"],
        "the retry waits for the pause to end"
    );

    // Showing the video starts capture, and a start that fails then is
    // retried by the desktop check as before.
    failing_starts.store(1, Ordering::Release);
    capture
        .apply(ControlCommand::VideoPaused(false))
        .await
        .unwrap();
    assert!(!capture.capture_running);
    check_desktop(&mut capture).await;
    assert!(capture.capture_running);
    assert_eq!(
        *calls.lock().unwrap(),
        ["end_stream", "start", "pause", "start", "start"]
    );
    let first = capture.slot.next().await;
    assert!(first.keyframe);
    assert_eq!(first.stream_id, capture.stream_id);
}

fn owner(name: &str) -> Owner {
    Owner::SignIn(name.into())
}

/// The prompts shown, and how to answer them: dropped when they close.
type Prompts = Arc<Mutex<Vec<(String, tokio::sync::oneshot::Sender<Decision>)>>>;

/// Capture control of a session that shows Ada's console, which she
/// accepted, on a computer where Bob is in a Remote Desktop session.
fn asking_control(session_id: &str) -> (CaptureControl, Arc<Computer>, Prompts) {
    let prompts = Prompts::default();
    let shown = Arc::clone(&prompts);
    let consent = Consent::asking_with(session_id, None, move |approval, session| {
        let (sender, answer) = tokio::sync::oneshot::channel();
        shown.lock().unwrap().push((session.label(), sender));
        Asking::for_test(approval.prompt(), session, answer)
    });
    consent.approval().record(Answer::Accepted);
    consent.record(
        &DesktopSession::Console,
        Some(owner("ada")),
        Answer::Accepted,
    );
    let desktop = |display: Display, name: &str| {
        let desktop = Desktop {
            session: display.session,
            owner: Some(owner(name)),
        };
        (display.id, desktop)
    };
    let computer = Arc::new(Computer {
        consent: Arc::clone(&consent),
        desktops: Mutex::new(vec![
            desktop(display(), "ada"),
            desktop(rdp_display(), "bob"),
        ]),
    });
    let streamer = Recorder {
        computer: Some(Arc::clone(&computer)),
        shown: Some(display().id),
        ..Recorder::new(&Arc::default(), H265_420)
    };
    let mut capture = control(streamer, H265_420, negotiated(), VideoStreamId(1));
    capture.displays.push(rdp_display());
    capture.consent = Some(consent);
    (capture, computer, prompts)
}

async fn answer_as(capture: &mut CaptureControl, name: &str, decision: Decision) {
    let _ = capture
        .answered(Answered {
            decision,
            owner: Some(owner(name)),
        })
        .await;
}

async fn pick(capture: &mut CaptureControl, display: Display) {
    let _ = capture
        .apply(ControlCommand::SelectDisplay(display.id))
        .await;
}

fn asked(prompts: &Prompts) -> Vec<String> {
    let prompts = prompts.lock().unwrap();
    prompts.iter().map(|(session, _)| session.clone()).collect()
}

/// Whether the prompt shown last is still open.
fn open(prompts: &Prompts) -> bool {
    prompts
        .lock()
        .unwrap()
        .last()
        .is_some_and(|(_, answer)| !answer.is_closed())
}

/// Closing a prompt takes a thread of its own.
fn wait_closed(prompts: &Prompts) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while open(prompts) {
        assert!(
            std::time::Instant::now() < deadline,
            "the prompt never closed"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_answer_is_not_the_next_users_who_took_the_desktop_meanwhile() {
    let _answers = ANSWER_LOCK.lock().await;
    let (mut capture, computer, prompts) = asking_control("taken-over");
    pick(&mut capture, rdp_display()).await;
    computer.desktops.lock().unwrap()[1].1.owner = Some(owner("eve"));
    // The policy accepts for Bob, just as Eve has come to the desktop.
    answer_as(&mut capture, "eve", Decision::Accepted).await;
    assert_eq!(capture.active_display, display());
    assert_eq!(asked(&prompts).len(), 2);
    assert!(open(&prompts));
}

#[tokio::test(flavor = "current_thread")]
async fn another_users_desktop_is_shown_once_they_accept_and_the_viewer_stays_until_then() {
    let _answers = ANSWER_LOCK.lock().await;
    let (mut capture, _computer, prompts) = asking_control("pick-accepted");
    pick(&mut capture, rdp_display()).await;
    let bob = rdp_display().session.label();
    assert_eq!(asked(&prompts), std::slice::from_ref(&bob));
    // The console's stream goes on untouched, and picking it again while
    // Bob is asked, or his display, changes nothing about that.
    assert!(capture.capture_running && !capture.held);
    assert_eq!(capture.active_display, display());
    assert_eq!(capture.stream_id, VideoStreamId(1));
    pick(&mut capture, rdp_display()).await;
    assert_eq!(asked(&prompts).len(), 1);
    assert!(open(&prompts));

    answer_as(&mut capture, "bob", Decision::Accepted).await;
    assert_eq!(capture.active_display, rdp_display());
    assert!(capture.asking.is_none());

    // Neither is asked again on the way back and forth.
    pick(&mut capture, display()).await;
    assert_eq!(capture.active_display, display());
    pick(&mut capture, rdp_display()).await;
    assert_eq!(capture.active_display, rdp_display());
    assert_eq!(asked(&prompts).len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_refused_desktop_stays_refused_and_the_session_goes_on() {
    let _answers = ANSWER_LOCK.lock().await;
    // The policy of the tests refuses when nobody answers.
    for (session_id, decision) in [
        ("pick-declined", Decision::Declined),
        ("pick-unanswered", Decision::TimedOut),
        ("pick-idle", Decision::LockedAndIdle),
    ] {
        let (mut capture, computer, prompts) = asking_control(session_id);
        pick(&mut capture, rdp_display()).await;
        answer_as(&mut capture, "bob", decision).await;
        assert_eq!(capture.active_display, display());
        assert!(capture.capture_running);
        pick(&mut capture, rdp_display()).await;
        assert_eq!(asked(&prompts).len(), 1);
        assert_eq!(capture.active_display, display());
        // Whoever has that session next is another user.
        computer.sign_in(rdp_display().id, "eve");
        pick(&mut capture, rdp_display()).await;
        assert_eq!(asked(&prompts).len(), 2);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn picking_the_display_shown_cancels_the_prompt() {
    let _answers = ANSWER_LOCK.lock().await;
    let (mut capture, _computer, prompts) = asking_control("pick-cancelled");
    pick(&mut capture, rdp_display()).await;
    pick(&mut capture, display()).await;
    assert!(capture.asking.is_none() && capture.capture_running);
    wait_closed(&prompts);
    // Nothing was answered, so the next time asks again.
    pick(&mut capture, rdp_display()).await;
    assert_eq!(asked(&prompts).len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn a_user_who_gives_up_the_desktop_while_asked_is_not_asked_any_more() {
    let _answers = ANSWER_LOCK.lock().await;
    let (mut capture, computer, prompts) = asking_control("asked-left");
    let check = |capture: &mut CaptureControl| {
        capture.asking.as_mut().unwrap().checked -= ASKING_CHECK_INTERVAL;
    };
    pick(&mut capture, rdp_display()).await;
    check(&mut capture);
    check_desktop(&mut capture).await;
    assert_eq!(asked(&prompts).len(), 1);
    computer.sign_in(rdp_display().id, "eve");
    check(&mut capture);
    check_desktop(&mut capture).await;
    assert_eq!(asked(&prompts).len(), 2, "Eve is asked anew");
    assert!(open(&prompts));
    computer.desktops.lock().unwrap().pop();
    check(&mut capture);
    check_desktop(&mut capture).await;
    assert!(capture.asking.is_none());
    assert!(capture.capture_running);
    assert_eq!(capture.active_display, display());
}

#[tokio::test(flavor = "current_thread")]
async fn a_console_another_user_takes_shows_nothing_until_they_accept() {
    let _answers = ANSWER_LOCK.lock().await;
    let (mut capture, computer, prompts) = asking_control("console-taken");
    computer.sign_in(display().id, "carol");
    check_desktop(&mut capture).await;
    assert!(capture.held && !capture.capture_running);
    assert_eq!(asked(&prompts), [DesktopSession::Console.label()]);
    // Nothing the viewer sends starts capture, asks again or ends the
    // session, each of which would fail the command.
    for command in [
        ControlCommand::Quality(VideoQuality {
            preset: QualityPreset::Sharp,
            bandwidth_limit_bits_per_second: None,
        }),
        ControlCommand::Chroma(ChromaMode::Yuv444),
        ControlCommand::Recording(true),
    ] {
        capture.apply(command).await.unwrap();
    }
    check_desktop(&mut capture).await;
    assert!(capture.held && !capture.capture_running);
    assert_eq!(asked(&prompts).len(), 1);

    answer_as(&mut capture, "carol", Decision::Declined).await;
    check_desktop(&mut capture).await;
    assert!(capture.held && !capture.capture_running);
    assert_eq!(asked(&prompts).len(), 1);
    // Another desktop is still there to pick.
    pick(&mut capture, rdp_display()).await;
    answer_as(&mut capture, "bob", Decision::Accepted).await;
    assert!(capture.capture_running && !capture.held);
    assert_eq!(capture.active_display, rdp_display());

    // Ada is back: she accepted already.
    computer.sign_in(display().id, "ada");
    pick(&mut capture, display()).await;
    assert_eq!(capture.active_display, display());
    // And Dave after her accepts.
    computer.sign_in(display().id, "dave");
    check_desktop(&mut capture).await;
    assert!(capture.held);
    answer_as(&mut capture, "dave", Decision::Accepted).await;
    assert!(capture.capture_running && !capture.held);
}

#[tokio::test(flavor = "current_thread")]
async fn a_switch_to_a_desktop_that_changes_hands_meanwhile_goes_back() {
    let _answers = ANSWER_LOCK.lock().await;
    let (mut capture, computer, prompts) = asking_control("switch-raced");
    let error = NotAccepted(computer.desktop(rdp_display().id).unwrap()).into();
    let candidates = capture.candidates();
    let _ = capture
        .recover_failed_switch(rdp_display(), &candidates, error)
        .await;
    assert_eq!(capture.active_display, display());
    assert!(capture.capture_running);
    let _ = prompts;
}
