use super::app::{RemoteView, VideoHostView, activate_application};
use super::*;
use crate::latency::FrameTiming;
use crate::reconnect::ReconnectStatus;
use dispatch2::DispatchTime;
use std::sync::OnceLock;

thread_local! {
    /// AppKit and Core Animation objects never leave the main thread.
    static UI: RefCell<Option<MacUi>> = const { RefCell::new(None) };
}

struct QueuedFrame {
    frame: EncodedFrame,
    received_at_us: u64,
}

struct Shared {
    id: u64,
    queued: Mutex<VecDeque<QueuedFrame>>,
    scheduled: AtomicBool,
    failure: Mutex<Option<String>>,
    replaced: AtomicU64,
    submitted: AtomicU64,
    first_presented: OnceLock<Instant>,
    dropped_by_renderer: AtomicU64,
    recovering: AtomicBool,
    resetting: AtomicBool,
    control: ControlSink,
    debug: DebugInfo,
}

const MAX_PRESENTER_QUEUE_FRAMES: usize = 15;
/// Main-queue blocks can run from nested AppKit event loops (modals, menus,
/// live resize). Work that finds the UI state already borrowed is retried
/// after this delay instead of panicking across dispatch's `extern "C"` frame.
const UI_BUSY_RETRY: Duration = Duration::from_millis(50);
const COUNTDOWN_REFRESH: Duration = Duration::from_millis(250);

impl Shared {
    fn begin_recovery(&self, stream_id: VideoStreamId) {
        if !self.recovering.swap(true, Ordering::AcqRel) {
            self.control
                .send(SessionMessage::RequestKeyframe { stream_id });
            tracing::warn!(
                stream_id = stream_id.0,
                "macOS presenter dropped a video reference; requesting a recovery keyframe"
            );
        }
    }
}

/// Lets frames through again when dropped, as a reset ends, answered or not.
struct Resetting(Arc<Shared>);

impl Drop for Resetting {
    fn drop(&mut self) {
        self.0.resetting.store(false, Ordering::Release);
    }
}

pub struct Presenter {
    shared: Arc<Shared>,
    stopped: bool,
}

impl Presenter {
    pub fn start(
        format: VideoFormat,
        active_display: Display,
        displays: Vec<Display>,
        control: ControlSink,
        debug: DebugInfo,
    ) -> anyhow::Result<Self> {
        if !decode_supported(format.codec) {
            bail!("macOS has no hardware decoder for {:?}", format.codec);
        }
        let id = NEXT_PRESENTER_ID.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            presenter_id = id,
            display_id = active_display.id.0,
            width = format.width,
            height = format.height,
            fps = format.frames_per_second,
            bitrate_bits_per_second = format.bitrate_bits_per_second,
            codec = ?format.codec,
            hardware_decode = hardware_decode_supported(format.codec),
            "starting macOS video presenter"
        );
        let shared = Arc::new(Shared {
            id,
            queued: Mutex::new(VecDeque::with_capacity(MAX_PRESENTER_QUEUE_FRAMES)),
            scheduled: AtomicBool::new(false),
            failure: Mutex::new(None),
            replaced: AtomicU64::new(0),
            submitted: AtomicU64::new(0),
            first_presented: OnceLock::new(),
            dropped_by_renderer: AtomicU64::new(0),
            recovering: AtomicBool::new(false),
            resetting: AtomicBool::new(false),
            control: control.clone(),
            debug: debug.clone(),
        });
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        DispatchQueue::main().exec_async(move || {
            // A replacement window opens where the one it replaces was.
            let frame = UI.with(|state| {
                state
                    .try_borrow()
                    .ok()?
                    .as_ref()
                    .map(|ui| ui.window.frame())
            });
            let result = MacUi::new(id, format, active_display, displays, control, debug, frame)
                .and_then(|ui| {
                    UI.with(|state| {
                        let Ok(mut state) = state.try_borrow_mut() else {
                            ui.close();
                            bail!("macOS viewer UI state is busy");
                        };
                        if let Some(old) = state.replace(ui) {
                            old.close();
                        }
                        Ok(())
                    })
                });
            let _ = started_tx.send(result);
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .context("macOS main thread did not create the viewer window")??;
        Ok(Self {
            shared,
            stopped: false,
        })
    }

    pub fn publish(&self, frame: EncodedFrame, received_at_us: u64) -> bool {
        let stream_id = frame.stream_id;
        let Ok(mut queued) = self.shared.queued.lock() else {
            return false;
        };
        if self.shared.resetting.load(Ordering::Acquire) {
            self.shared.replaced.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if self.shared.recovering.load(Ordering::Acquire) && !frame.keyframe {
            self.shared.replaced.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if queued.len() >= MAX_PRESENTER_QUEUE_FRAMES && !frame.keyframe {
            self.shared
                .replaced
                .fetch_add(queued.len() as u64 + 1, Ordering::Relaxed);
            queued.clear();
            drop(queued);
            self.shared.begin_recovery(stream_id);
            return false;
        }
        if frame.keyframe
            && (self.shared.recovering.load(Ordering::Acquire)
                || queued.len() >= MAX_PRESENTER_QUEUE_FRAMES)
        {
            self.shared
                .replaced
                .fetch_add(queued.len() as u64, Ordering::Relaxed);
            queued.clear();
            self.shared.debug.set_presenter_frames_dropped(
                self.shared.replaced.load(Ordering::Relaxed)
                    + self.shared.dropped_by_renderer.load(Ordering::Relaxed),
            );
        }
        queued.push_back(QueuedFrame {
            frame,
            received_at_us,
        });
        self.shared.recovering.store(false, Ordering::Release);
        drop(queued);
        schedule_latest(Arc::clone(&self.shared));
        true
    }

    /// Whether [`Self::reset_stream`] can take `next` in the current window.
    pub fn can_reset_in_place(current: VideoFormat, next: VideoFormat) -> bool {
        // The sample-buffer layer reads dimensions from the replacement keyframe.
        // Display identity and resolution do not require a new native window.
        current.codec == next.codec && current.pixel_format == next.pixel_format
    }

    /// Moves the window to a replacement stream. The main thread applies it,
    /// so a busy main thread holds the reset up and it may time out.
    ///
    /// The reset is handed to the main thread before this returns; the
    /// future only waits for the answer and borrows nothing, so the caller
    /// can release the presenter first. Frames published meanwhile are
    /// dropped.
    pub fn reset_stream(
        &self,
        format: VideoFormat,
        display: Display,
        displays: Vec<Display>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static {
        self.shared.resetting.store(true, Ordering::Release);
        self.shared.recovering.store(true, Ordering::Release);
        if let Ok(mut queued) = self.shared.queued.lock() {
            self.shared
                .replaced
                .fetch_add(queued.len() as u64, Ordering::Relaxed);
            queued.clear();
        }

        let id = self.shared.id;
        let resetting = Resetting(Arc::clone(&self.shared));
        let (reset_tx, reset_rx) = tokio::sync::oneshot::channel::<anyhow::Result<()>>();
        DispatchQueue::main().exec_async(move || {
            let result = UI.with(|state| {
                let mut state = state
                    .try_borrow_mut()
                    .ok()
                    .context("macOS viewer UI state is busy")?;
                let ui = state
                    .as_mut()
                    .filter(|ui| ui.id == id)
                    .context("macOS viewer window is no longer available")?;
                ui.reset_stream(format)?;
                ui.window
                    .setTitle(&NSString::from_str(&window_title(&display.name)));
                ui.input_view.configure_display(
                    display,
                    displays,
                    format.source_width,
                    format.source_height,
                );
                Ok(())
            });
            let _ = reset_tx.send(result);
        });
        async move {
            let _resetting = resetting;
            tokio::time::timeout(Duration::from_secs(5), reset_rx)
                .await
                .context("macOS main thread did not reset the video decoder")
                .and_then(|answer| {
                    answer.context("macOS main thread did not reset the video decoder")
                })
                .and_then(|result| result)
        }
    }

    pub fn set_agent_pointer_display(&self, display_id: Option<meshrmm_protocol::DisplayId>) {
        exec_with_ui(self.shared.id, move |ui| {
            ui.input_view.set_agent_pointer_display(display_id);
        });
    }

    /// Replaces the displays the window offers, leaving the stream and its
    /// decoder alone.
    pub fn set_displays(&self, displays: Vec<Display>) {
        exec_with_ui(self.shared.id, move |ui| {
            ui.input_view.set_displays(displays.clone());
        });
    }

    /// Agent status can change on a static desktop that sends no frames.
    pub fn refresh_controls(&self) {
        let id = self.shared.id;
        exec_with_ui(id, move |ui| {
            ui.input_view.refresh_debug(false);
            if ui.input_view.show_approval_banner() {
                schedule_approval_refresh(id);
            }
        });
    }

    /// Shows why the window is waiting for the connection to be restored,
    /// or hides that (`None`).
    pub fn set_reconnect_status(&self, status: Option<ReconnectStatus>) {
        let id = self.shared.id;
        exec_with_ui(id, move |ui| {
            if ui.input_view.set_reconnect_status(status.clone()) {
                schedule_reconnect_refresh(id);
            }
        });
    }

    pub fn set_cursor_shape(&self, shape: CursorShape) {
        exec_with_ui(self.shared.id, move |ui| {
            ui.input_view.set_cursor_shape(shape)
        });
    }

    pub fn first_presented_at(&self) -> Option<Instant> {
        self.shared.first_presented.get().copied()
    }

    pub fn poll_ended(&self) -> Option<Result<(), String>> {
        let id = self.shared.id;
        let shared = Arc::clone(&self.shared);
        // Decoder failures happen asynchronously and may be the last activity
        // on a static desktop. Poll UI health independently of frame arrival
        // so HEVC failures still trigger the negotiated H.264 fallback.
        DispatchQueue::main().exec_async(move || {
            // A busy UI is simply checked again on the next poll.
            let failure = UI.with(|state| {
                state
                    .try_borrow()
                    .ok()?
                    .as_ref()
                    .filter(|ui| ui.id == id)
                    .and_then(|ui| {
                        ui.observe_presentation(&shared);
                        ui.presentation_failure()
                    })
            });
            if let Some(failure) = failure
                && let Ok(mut current) = shared.failure.lock()
                && current.is_none()
            {
                *current = Some(failure);
            }
        });
        self.shared
            .failure
            .lock()
            .ok()
            .and_then(|mut failure| failure.take())
            .map(|failure| {
                if failure == "macOS viewer window was closed" {
                    Ok(())
                } else {
                    Err(failure)
                }
            })
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let id = self.shared.id;
        DispatchQueue::main().exec_async(move || close_ui(id));
        tracing::info!(
            presenter_id = self.shared.id,
            latest_frames_dropped = self.shared.replaced.load(Ordering::Relaxed),
            renderer_frames_dropped = self.shared.dropped_by_renderer.load(Ordering::Relaxed),
            frames_submitted = self.shared.submitted.load(Ordering::Relaxed),
            "macOS video presenter stopped"
        );
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Retries `work` on the main queue until the UI state can be borrowed. Work
/// for a replaced or closed presenter is discarded.
/// Refreshes the open session window's controls, from any thread. Unlike
/// [`Presenter::refresh_controls`] it needs no presenter, so state that
/// outlives reconnects can show its changes without a frame arriving.
pub fn refresh_open_controls() {
    DispatchQueue::main().exec_async(|| {
        UI.with(|state| {
            if let Ok(state) = state.try_borrow()
                && let Some(ui) = state.as_ref()
            {
                ui.input_view.refresh_debug(false);
            }
        });
    });
}

fn exec_with_ui(id: u64, work: impl Fn(&MacUi) + Send + 'static) {
    DispatchQueue::main().exec_async(move || run_with_ui(id, work));
}

fn run_with_ui(id: u64, work: impl Fn(&MacUi) + Send + 'static) {
    let ran = UI.with(|state| {
        let Ok(state) = state.try_borrow() else {
            return false;
        };
        if let Some(ui) = state.as_ref().filter(|ui| ui.id == id) {
            work(ui);
        }
        true
    });
    if !ran {
        retry_on_main(move || run_with_ui(id, work));
    }
}

fn close_ui(id: u64) {
    let closed = UI.with(|state| {
        let Ok(mut state) = state.try_borrow_mut() else {
            return false;
        };
        if state.as_ref().is_some_and(|ui| ui.id == id)
            && let Some(ui) = state.take()
        {
            ui.close();
        }
        true
    });
    if !closed {
        retry_on_main(move || close_ui(id));
    }
}

/// Keeps the reconnect panel's elapsed time and countdown current until the
/// panel is hidden or the window closes.
fn schedule_reconnect_refresh(id: u64) {
    schedule_countdown_refresh(id, |ui| ui.input_view.refresh_reconnect_status());
}

/// Keeps the desktop approval banner's countdown current, likewise.
fn schedule_approval_refresh(id: u64) {
    schedule_countdown_refresh(id, |ui| ui.input_view.refresh_approval_banner());
}

/// Runs `refresh` until it returns false or the window closes. More often
/// than once a second, so the counts do not skip a second.
fn schedule_countdown_refresh(id: u64, refresh: fn(&MacUi) -> bool) {
    let when = DispatchTime::try_from(COUNTDOWN_REFRESH).unwrap_or(DispatchTime::NOW);
    let work = move || {
        run_with_ui(id, move |ui| {
            if refresh(ui) {
                schedule_countdown_refresh(id, refresh);
            }
        });
    };
    if DispatchQueue::main().after(when, work).is_err() {
        tracing::warn!("macOS viewer could not schedule a countdown refresh");
    }
}

fn retry_on_main(work: impl FnOnce() + Send + 'static) {
    tracing::debug!("macOS viewer UI state is busy; retrying main-thread work");
    let when = DispatchTime::try_from(UI_BUSY_RETRY).unwrap_or(DispatchTime::NOW);
    if DispatchQueue::main().after(when, work).is_err() {
        tracing::warn!("macOS viewer could not schedule busy UI work");
    }
}

fn schedule_latest(shared: Arc<Shared>) {
    if shared
        .scheduled
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    DispatchQueue::main().exec_async(move || present_latest(shared));
}

fn present_latest(shared: Arc<Shared>) {
    let presented = UI.with(|state| {
        // Leave frames queued and `scheduled` set while the UI is busy so
        // publishers do not stack duplicate blocks.
        let mut state = state.try_borrow_mut().ok()?;
        let queued = shared
            .queued
            .lock()
            .ok()
            .and_then(|mut frames| frames.pop_front());
        Some(queued.map(|queued| {
            let stream_id = queued.frame.stream_id;
            let result = state
                .as_mut()
                .filter(|ui| ui.id == shared.id)
                .context("macOS viewer window is no longer available")
                .and_then(|ui| {
                    let result = ui.enqueue(queued);
                    ui.observe_presentation(&shared);
                    result
                });
            (stream_id, result)
        }))
    });
    let Some(presented) = presented else {
        retry_on_main(move || present_latest(shared));
        return;
    };
    if let Some((stream_id, result)) = presented {
        match result {
            Ok(true) => {
                shared.submitted.fetch_add(1, Ordering::Relaxed);
            }
            Ok(false) => {
                shared.dropped_by_renderer.fetch_add(1, Ordering::Relaxed);
                shared.begin_recovery(stream_id);
                if let Ok(mut frames) = shared.queued.lock() {
                    shared
                        .replaced
                        .fetch_add(frames.len() as u64, Ordering::Relaxed);
                    frames.clear();
                }
                shared.debug.set_presenter_frames_dropped(
                    shared.replaced.load(Ordering::Relaxed)
                        + shared.dropped_by_renderer.load(Ordering::Relaxed),
                );
            }
            Err(error) => {
                if let Ok(mut failure) = shared.failure.lock() {
                    *failure = Some(error.to_string());
                }
            }
        }
    }
    shared.scheduled.store(false, Ordering::Release);
    if shared.queued.lock().is_ok_and(|queued| !queued.is_empty()) {
        schedule_latest(shared);
    }
}

struct MacUi {
    id: u64,
    window: Retained<NSWindow>,
    layer: Retained<AVSampleBufferDisplayLayer>,
    input_view: Retained<RemoteView>,
    format_description: Option<CFRetained<CMFormatDescription>>,
    waiting_for_keyframe: bool,
    frames_per_second: i32,
    frames_submitted: u64,
    total_frames_submitted: u64,
    stats_started: Instant,
    statistics_log: crate::debug::StatisticsLog,
    debug: DebugInfo,
    codec: Codec,
    layer_backpressured: bool,
}

impl MacUi {
    fn new(
        id: u64,
        format: VideoFormat,
        active_display: Display,
        displays: Vec<Display>,
        control: ControlSink,
        debug: DebugInfo,
        frame: Option<NSRect>,
    ) -> anyhow::Result<Self> {
        let mtm =
            MainThreadMarker::new().context("AppKit must be initialized on the main thread")?;
        tracing::info!(
            presenter_id = id,
            display_id = active_display.id.0,
            codec = ?format.codec,
            "creating macOS viewer window"
        );
        // At the picture's full size, which a stream scaled down for a slow
        // network keeps.
        let (width, height) = (
            f64::from(format.source_width.max(1)),
            f64::from(format.source_height.max(1)),
        );
        let scale = (1440.0_f64 / width)
            .min((900.0_f64 - VIEWER_TOOLBAR_HEIGHT) / height)
            .min(1.0);
        let rect = NSRect {
            origin: NSPoint { x: 0.0, y: 0.0 },
            size: NSSize {
                width: width * scale,
                height: height * scale + VIEWER_TOOLBAR_HEIGHT,
            },
        };
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        // Safety: all AppKit construction occurs on the process main thread.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // NSWindow releases itself when the user closes it by default. Keep the
        // window alive until MacUi is dropped so queued frames can safely detect
        // that it was closed and end the remote session.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        window.setTitlebarAppearsTransparent(true);
        // An empty compact toolbar makes the title bar as tall as the viewer's
        // own toolbar, which the content view draws under it, and centers
        // the window buttons in it. Clicks still reach the content view.
        let title_bar = objc2_app_kit::NSToolbar::new(mtm);
        window.setToolbar(Some(&title_bar));
        window.setToolbarStyle(objc2_app_kit::NSWindowToolbarStyle::UnifiedCompact);
        // The content view handles mouse input for the remote desktop. Making
        // the window movable by its background causes AppKit to turn drags on
        // that view into local window moves instead of remote pointer drags.
        // The native title bar remains draggable without this setting.
        window.setMovableByWindowBackground(false);
        window.setTitle(&NSString::from_str(&window_title(&active_display.name)));
        let view = RemoteView::new(
            mtm,
            rect,
            active_display,
            displays,
            format.source_width,
            format.source_height,
            control,
            debug.clone(),
        );
        window.setContentMinSize(NSSize::new(730., 240.));
        window.setContentView(Some(&view));
        window.setDelegate(Some(ProtocolObject::from_ref(&*view)));
        let layer = unsafe { AVSampleBufferDisplayLayer::new() };
        // Safety: this reads an immutable AVFoundation framework constant.
        let video_gravity = unsafe { AVLayerVideoGravityResizeAspect }
            .context("AVFoundation video gravity constant is unavailable")?;
        unsafe {
            layer.setVideoGravity(video_gravity);
        }
        let mut video_bounds = view.bounds();
        video_bounds.size.height = (video_bounds.size.height - VIEWER_TOOLBAR_HEIGHT).max(1.0);
        let video_host = VideoHostView::new(mtm, video_bounds);
        video_host.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        // This child has no subviews, so it can safely be layer-hosting. Keep
        // RemoteView itself as a normal AppKit hierarchy for the title bar controls.
        video_host.setLayer(Some(&layer));
        video_host.setWantsLayer(true);
        view.addSubview_positioned_relativeTo(&video_host, NSWindowOrderingMode::Below, None);
        window.setAcceptsMouseMovedEvents(true);
        match frame {
            Some(frame) => window.setFrame_display(frame, false),
            None => window.center(),
        }
        close_connecting_window();
        activate_application(mtm);
        window.makeKeyAndOrderFront(None);
        window.orderFrontRegardless();
        if !window.makeFirstResponder(Some(&view)) {
            tracing::warn!("macOS viewer could not acquire remote-input focus");
        }
        tracing::info!(
            presenter_id = id,
            codec = ?format.codec,
            "macOS viewer window is visible"
        );

        Ok(Self {
            id,
            window,
            layer,
            input_view: view,
            format_description: None,
            waiting_for_keyframe: true,
            frames_per_second: i32::from(format.frames_per_second.max(1)),
            frames_submitted: 0,
            total_frames_submitted: 0,
            stats_started: Instant::now(),
            statistics_log: Default::default(),
            debug,
            codec: format.codec,
            layer_backpressured: false,
        })
    }

    #[allow(deprecated)]
    fn reset_stream(&mut self, format: VideoFormat) -> anyhow::Result<()> {
        if self.codec != format.codec {
            bail!(
                "cannot reset a {:?} presenter for a {:?} stream",
                self.codec,
                format.codec
            );
        }
        tracing::info!(
            presenter_id = self.id,
            codec = ?self.codec,
            bitrate_bits_per_second = format.bitrate_bits_per_second,
            "resetting macOS video decoder without replacing its window"
        );
        // Keep the last decoded desktop visible while the replacement capture
        // stream produces its bootstrap keyframe. Removing the current image
        // makes every Agent-side encoder restart look like a viewer refresh.
        unsafe { self.layer.flush() };
        self.format_description = None;
        self.waiting_for_keyframe = true;
        self.frames_per_second = i32::from(format.frames_per_second.max(1));
        self.frames_submitted = 0;
        self.stats_started = Instant::now();
        self.layer_backpressured = false;
        Ok(())
    }

    #[allow(deprecated)]
    fn enqueue(&mut self, queued: QueuedFrame) -> anyhow::Result<bool> {
        if self.input_view.window_closed() {
            bail!("macOS viewer window was closed");
        }
        if unsafe { self.layer.requiresFlushToResumeDecoding() } {
            tracing::warn!(
                presenter_id = self.id,
                codec = ?self.codec,
                "AVSampleBufferDisplayLayer requires a flush to resume decoding"
            );
            unsafe { self.layer.flush() };
            self.format_description = None;
            self.waiting_for_keyframe = true;
        }
        if let Some(failure) = self.decoder_failure() {
            bail!(failure);
        }
        if self.waiting_for_keyframe && !queued.frame.keyframe {
            return Ok(false);
        }

        let converted = annex_b_to_length_prefixed(&queued.frame.data, self.codec)?;
        if self.format_description.is_none() {
            let sps = converted
                .sequence_parameter_set
                .as_deref()
                .with_context(|| format!("bootstrap keyframe is missing a {:?} SPS", self.codec))?;
            let pps = converted
                .picture_parameter_set
                .as_deref()
                .with_context(|| format!("bootstrap keyframe is missing a {:?} PPS", self.codec))?;
            self.format_description = Some(match self.codec {
                Codec::H264 => create_h264_format_description(sps, pps)?,
                Codec::H265 => {
                    let vps = converted
                        .video_parameter_set
                        .as_deref()
                        .context("bootstrap keyframe is missing an H.265 VPS")?;
                    create_h265_format_description(vps, sps, pps)?
                }
            });
            self.waiting_for_keyframe = false;
        }
        if !unsafe { self.layer.isReadyForMoreMediaData() } {
            if !self.layer_backpressured {
                tracing::warn!(
                    presenter_id = self.id,
                    codec = ?self.codec,
                    frame_id = queued.frame.frame_id,
                    "macOS video layer stopped accepting media data"
                );
                self.layer_backpressured = true;
            }
            return Ok(false);
        }
        if self.layer_backpressured {
            tracing::info!(
                presenter_id = self.id,
                codec = ?self.codec,
                frame_id = queued.frame.frame_id,
                "macOS video layer resumed accepting media data"
            );
            self.layer_backpressured = false;
        }

        let sample = create_sample_buffer(
            &converted.data,
            self.format_description
                .as_deref()
                .context("video format description is unavailable")?,
            queued.frame.frame_id,
            self.frames_per_second,
        )?;
        let mut timing = FrameTiming::new(&queued.frame, queued.received_at_us);
        timing.decode_started_us = monotonic_timestamp_us();
        unsafe { self.layer.enqueueSampleBuffer(&sample) };
        self.debug.latency.frame_handed_over(&timing);
        self.frames_submitted += 1;
        self.total_frames_submitted += 1;
        self.input_view.refresh_debug(false);
        let elapsed = self.stats_started.elapsed();
        if elapsed >= Duration::from_secs(2) {
            let present_fps = self.frames_submitted as f64 / elapsed.as_secs_f64();
            self.debug
                .update_presentation(None, present_fps, self.total_frames_submitted, None, 0);
            if self.statistics_log.due() {
                tracing::info!(
                    submit_fps = present_fps,
                    frames_submitted = self.frames_submitted,
                    receive_to_submit_us =
                        monotonic_timestamp_us().saturating_sub(queued.received_at_us),
                    ready_for_display = unsafe { self.layer.isReadyForDisplay() },
                    codec = ?self.codec,
                    "macOS hardware decode/presentation statistics"
                );
            }
            self.frames_submitted = 0;
            self.stats_started = Instant::now();
        }
        Ok(true)
    }

    #[allow(deprecated)]
    fn decoder_failure(&self) -> Option<String> {
        if unsafe { self.layer.status() } != AVQueuedSampleBufferRenderingStatus::Failed
            || unsafe { self.layer.requiresFlushToResumeDecoding() }
        {
            return None;
        }
        let detail = unsafe { self.layer.error() }
            .map(|error| error.localizedDescription().to_string())
            .unwrap_or_else(|| "unknown AVFoundation decoder error".into());
        Some(format!(
            "macOS {:?} hardware decoder failed: {detail}",
            self.codec
        ))
    }

    /// Enqueue succeeds before AVFoundation decodes. Only ReadyForDisplay
    /// confirms a decoded image, including a static desktop's single frame.
    #[allow(deprecated)]
    fn observe_presentation(&self, shared: &Shared) {
        if self.total_frames_submitted > 0
            && self.decoder_failure().is_none()
            && unsafe { self.layer.isReadyForDisplay() }
        {
            shared.first_presented.get_or_init(Instant::now);
        }
    }

    fn presentation_failure(&self) -> Option<String> {
        if self.input_view.window_closed() {
            return Some("macOS viewer window was closed".into());
        }
        self.decoder_failure()
    }

    #[allow(deprecated)]
    fn close(self) {
        tracing::info!(
            presenter_id = self.id,
            codec = ?self.codec,
            visible = self.window.isVisible(),
            key_window = self.window.isKeyWindow(),
            "closing macOS viewer window"
        );
        if self.window.isKeyWindow() {
            self.input_view.disable_input();
        } else {
            // A replaced/background window already disabled input when it
            // resigned key status. Do not disable a newer foreground window
            // that shares the same transport gate.
            self.input_view.release_input();
        }
        self.input_view.remove_key_up_monitor();
        unsafe { self.layer.flushAndRemoveImage() };
        self.window.orderOut(None);
    }
}

fn create_h265_format_description(
    vps: &[u8],
    sps: &[u8],
    pps: &[u8],
) -> anyhow::Result<CFRetained<CMFormatDescription>> {
    let mut pointers = [
        NonNull::new(vps.as_ptr().cast_mut()).context("H.265 VPS is empty")?,
        NonNull::new(sps.as_ptr().cast_mut()).context("H.265 SPS is empty")?,
        NonNull::new(pps.as_ptr().cast_mut()).context("H.265 PPS is empty")?,
    ];
    let mut sizes = [vps.len(), sps.len(), pps.len()];
    let mut description: *const CMFormatDescription = ptr::null();
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            None,
            pointers.len(),
            NonNull::new(pointers.as_mut_ptr()).context("H.265 parameter pointers are null")?,
            NonNull::new(sizes.as_mut_ptr()).context("H.265 parameter sizes are null")?,
            4,
            None,
            NonNull::from(&mut description),
        )
    };
    check_status(status, "CoreMedia rejected H.265 parameter sets")?;
    let description = NonNull::new(description.cast_mut())
        .context("CoreMedia returned no H.265 format description")?;
    Ok(unsafe { CFRetained::from_raw(description) })
}

fn create_h264_format_description(
    sps: &[u8],
    pps: &[u8],
) -> anyhow::Result<CFRetained<CMFormatDescription>> {
    let mut pointers = [
        NonNull::new(sps.as_ptr().cast_mut()).context("H.264 SPS is empty")?,
        NonNull::new(pps.as_ptr().cast_mut()).context("H.264 PPS is empty")?,
    ];
    let mut sizes = [sps.len(), pps.len()];
    let mut description: *const CMFormatDescription = ptr::null();
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromH264ParameterSets(
            None,
            pointers.len(),
            NonNull::new(pointers.as_mut_ptr()).context("H.264 parameter pointers are null")?,
            NonNull::new(sizes.as_mut_ptr()).context("H.264 parameter sizes are null")?,
            4,
            NonNull::from(&mut description),
        )
    };
    check_status(status, "CoreMedia rejected H.264 parameter sets")?;
    let description = NonNull::new(description.cast_mut())
        .context("CoreMedia returned no H.264 format description")?;
    // Safety: CoreMedia returned this object at +1 retain count.
    Ok(unsafe { CFRetained::from_raw(description) })
}

fn create_sample_buffer(
    data: &[u8],
    format: &CMFormatDescription,
    frame_id: u64,
    frames_per_second: i32,
) -> anyhow::Result<CFRetained<CMSampleBuffer>> {
    if data.is_empty() {
        bail!("cannot create an empty video sample");
    }
    let mut block: *mut CMBlockBuffer = ptr::null_mut();
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            data.len(),
            None,
            ptr::null(),
            0,
            data.len(),
            0,
            NonNull::from(&mut block),
        )
    };
    check_status(status, "CoreMedia H.264 block allocation failed")?;
    let block = NonNull::new(block).context("CoreMedia returned no H.264 block buffer")?;
    // Safety: CoreMedia returned this object at +1 retain count.
    let block = unsafe { CFRetained::from_raw(block) };
    let source = NonNull::new(data.as_ptr().cast_mut().cast::<c_void>())
        .context("H.264 sample pointer is null")?;
    check_status(
        unsafe { CMBlockBuffer::replace_data_bytes(source, &block, 0, data.len()) },
        "CoreMedia H.264 block copy failed",
    )?;

    let timing = CMSampleTimingInfo {
        duration: unsafe { CMTime::new(1, frames_per_second) },
        presentationTimeStamp: unsafe {
            CMTime::new(
                i64::try_from(frame_id).unwrap_or(i64::MAX),
                frames_per_second,
            )
        },
        decodeTimeStamp: unsafe { kCMTimeInvalid },
    };
    let size = data.len();
    let mut sample: *mut CMSampleBuffer = ptr::null_mut();
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &timing,
            1,
            &size,
            NonNull::from(&mut sample),
        )
    };
    check_status(status, "CoreMedia H.264 sample creation failed")?;
    let sample = NonNull::new(sample).context("CoreMedia returned no H.264 sample buffer")?;
    // Safety: CoreMedia returned this object at +1 retain count.
    let sample = unsafe { CFRetained::from_raw(sample) };
    set_display_immediately(&sample)?;
    Ok(sample)
}

fn set_display_immediately(sample: &CMSampleBuffer) -> anyhow::Result<()> {
    let attachments = unsafe { sample.sample_attachments_array(true) }
        .context("CoreMedia returned no sample attachment array")?;
    if attachments.count() == 0 {
        bail!("CoreMedia sample attachment array is empty");
    }
    let dictionary = unsafe { attachments.value_at_index(0) } as *const CFMutableDictionary;
    let dictionary =
        unsafe { dictionary.as_ref() }.context("CoreMedia sample attachment dictionary is null")?;
    let value: &CFBoolean =
        unsafe { kCFBooleanTrue }.context("CoreFoundation true value is unavailable")?;
    unsafe {
        CFMutableDictionary::set_value(
            Some(dictionary),
            kCMSampleAttachmentKey_DisplayImmediately as *const CFString as *const c_void,
            value as *const CFBoolean as *const c_void,
        )
    };
    Ok(())
}

fn check_status(status: i32, context: &'static str) -> anyhow::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        bail!("{context}: OSStatus {status}")
    }
}

type ActiveWindow = (Retained<NSWindow>, Retained<RemoteView>);

// Release the RefCell borrow before presenting a modal, which pumps AppKit events.
// `Err` means the UI state is borrowed by an outer caller on this thread.
fn active_window() -> Result<Option<ActiveWindow>, ()> {
    UI.with(|state| {
        let state = state.try_borrow().map_err(|_| ())?;
        Ok(state
            .as_ref()
            .filter(|ui| !ui.input_view.window_closed())
            .map(|ui| (ui.window.clone(), ui.input_view.clone())))
    })
}
pub(super) fn confirm_session_replacement() -> bool {
    // Keep the current session if its state cannot be inspected safely.
    active_window().is_ok_and(|active| active.is_none_or(|(_, view)| view.confirm_disconnect()))
}
pub(super) fn request_user_disconnect() -> bool {
    let Ok(active) = active_window() else {
        // Cancel termination rather than skip the disconnect confirmation.
        return true;
    };
    let Some((window, view)) = active else {
        return false;
    };
    if view.confirm_disconnect() {
        window.close();
    }
    // Closing the window lets the transport finish recording and signal a clean stop.
    true
}

/// The window title, naming the display and the viewer's shortcuts.
pub(crate) fn window_title(display: &str) -> String {
    let diagnostics =
        crate::preferences::shortcut_key(crate::shortcuts::ViewerShortcut::Diagnostics);
    format!(
        "MeshRMM Remote Desktop — {display} — {}",
        crate::shortcuts::hint(Some("Control-Option-Arrow"), diagnostics)
    )
}
