//! The screen and input of the session this process runs in. A console Agent
//! uses them directly; the installed Agent's session helpers serve them to the
//! coordinator.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::{
    ClipboardContent, CursorShape, Display, DisplayId, HeadlessResolution, RemoteInput, VideoFormat,
};

use super::capture::{self, Backend, CaptureSettings, Stream};
use super::display::Output;
use super::dmabuf::{DmaBufFrame, GpuFrames};
use super::encoder::{
    EncodedAccessUnit, EncoderSettings, FrameSink, RawFrame, StreamProfile, VideoEncoder,
};
use super::layout::{self, KeyPlan};
use super::{input, keep_awake, keyboard, pointer, ui, wallpaper};
use crate::remote::helper::protocol::{Event, InputState, SessionUi, StreamSettings};
use crate::remote::platform::ScreenInput;

/// How long a capture the display server started has to deliver its first
/// frame, which tells the stream's size. The backends wait up to 10 seconds
/// for the display server to start a capture and the coordinator 15 for the
/// helper to answer, so a start that needs both still answers in time.
///
/// A display that is asleep, or a compositor that draws only when something
/// changes, may send nothing until the technician moves the pointer, which
/// takes a started stream. So a capture that is still running after this
/// time starts at the display's size in the layout, as every stream once
/// did; if its first frame then has another size, as on a scaled display,
/// the stream ends there and the next start announces that frame's size.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the wait for the first frame checks whether the capture ended.
const FIRST_FRAME_POLL: Duration = Duration::from_millis(50);

/// A started stream. The displays are in the desktop's logical layout (see
/// [`super::display`]), which the viewer's normalized pointer positions are
/// mapped onto; the format is the size of the encoded pictures, from the
/// frames the capture delivers. With display scaling on Wayland the two
/// differ: a 3840x2160 panel at 200% is a 1920x1080 display streamed at
/// 3840x2160.
pub(crate) struct Started {
    pub displays: Vec<Display>,
    pub active_display: Display,
    pub format: VideoFormat,
    /// Whether the display is a virtual monitor added for the stream.
    pub virtual_display: bool,
}

/// The name viewers show for a virtual monitor.
const VIRTUAL_DISPLAY: &str = "Virtual display";

/// The displays to offer: the session's, or when it has none, a virtual
/// monitor of `headless`, the only display, which the capture adds.
fn displays_or_virtual(
    outputs: Vec<Output>,
    headless: HeadlessResolution,
) -> (Vec<Output>, Option<HeadlessResolution>) {
    if !outputs.is_empty() {
        return (outputs, None);
    }
    let output = Output {
        name: VIRTUAL_DISPLAY.to_owned(),
        x: 0,
        y: 0,
        width: headless.width,
        height: headless.height,
        primary: true,
    };
    (vec![output], Some(headless))
}

/// A running capture, and what it needs to start again with the same
/// settings.
struct Running {
    output: Output,
    /// The size of the virtual monitor the capture added, if it shows one.
    virtual_size: Option<HeadlessResolution>,
    settings: StreamSettings,
    /// The size of the frames the capture delivers, whose encoded size the
    /// stream announced.
    size: (u32, u32),
    /// What the encoder produces.
    profile: StreamProfile,
    gate: Arc<SizeGate>,
    stream: Box<dyn Stream>,
    encoder: Arc<VideoEncoder>,
    sink: FrameSink,
}

impl Running {
    /// Starts capturing `output` into a new encoder. Without `size`, waits up
    /// to `first_frame` for the first frame, whose size the stream then
    /// keeps; with it, the capture must keep that size, as when a capture
    /// starts again under a format already announced, and the encoder must
    /// produce what that format says.
    fn start(
        backend: &mut dyn Backend,
        output: Output,
        virtual_size: Option<HeadlessResolution>,
        settings: StreamSettings,
        sink: FrameSink,
        announced: Option<((u32, u32), StreamProfile)>,
        first_frame: Duration,
    ) -> anyhow::Result<Self> {
        let encoder = Arc::new(VideoEncoder::start(
            EncoderSettings {
                frames_per_second: settings.frames_per_second,
                bitrate_bits_per_second: settings.bitrate_bits_per_second,
                scale_percent: settings.scale_percent,
                codec: settings.codec,
                chroma: settings.chroma,
            },
            Arc::clone(&sink),
        )?);
        let profile = encoder.profile();
        if let Some((size, previous)) = announced
            && (
                previous.codec,
                previous.chroma,
                previous.encoded_size(size.0, size.1),
            ) != (
                profile.codec,
                profile.chroma,
                profile.encoded_size(size.0, size.1),
            )
        {
            bail!("the encoder no longer produces the stream's format");
        }
        let size = announced.map(|(size, _)| size);
        let gate = Arc::new(SizeGate::new(size));
        let frames: capture::FrameSink = {
            let (gate, encoder) = (Arc::clone(&gate), Arc::clone(&encoder));
            Arc::new(move |frame: &RawFrame<'_>| {
                if frame.encodable() && gate.admit((frame.width, frame.height)) {
                    encoder.submit(frame);
                }
            })
        };
        // Frames in GPU memory go through the same gate to the encoder.
        let gpu = encoder.dmabuf_formats().map(|formats| {
            let (gate, encoder) = (Arc::clone(&gate), Arc::clone(&encoder));
            GpuFrames {
                formats,
                sink: Arc::new(move |frame: &DmaBufFrame<'_>| {
                    !gate.admit((frame.width, frame.height)) || encoder.submit_dmabuf(frame)
                }),
            }
        });
        let capture = CaptureSettings {
            frames_per_second: profile.frames_per_second,
            capture_cursor: settings.capture_cursor,
            gpu,
        };
        let mut stream = match virtual_size {
            Some(size) => backend
                .start_virtual(size, capture, frames)
                .with_context(|| {
                    format!(
                        "the session has no monitor, and {} could not add a virtual one",
                        backend.name()
                    )
                })?,
            None => backend.start(&output, capture, frames)?,
        };
        let size = match size {
            Some(size) => size,
            None => match gate.wait_for_size(first_frame, || stream.poll_ended())? {
                Some(size) => size,
                None => {
                    let size = gate.assume((output.width, output.height));
                    tracing::warn!(
                        width = size.0,
                        height = size.1,
                        "the display server has sent no picture yet; starting the stream at the display's size"
                    );
                    size
                }
            },
        };
        Ok(Self {
            output,
            virtual_size,
            settings,
            size,
            profile,
            gate,
            stream,
            encoder,
            sink,
        })
    }

    /// The format the stream's frames are encoded in.
    fn format(&self) -> VideoFormat {
        stream_format(self.size, &self.settings, &self.profile)
    }

    /// Why the stream must end, once it must: the capture stopped, the
    /// encoder failed, or the frames changed size, which the viewer can
    /// learn only from a new stream.
    fn poll_ended(&mut self) -> Option<anyhow::Error> {
        if let Some(size) = self.gate.changed() {
            return Some(anyhow::anyhow!(
                "the captured display changed from {}x{} to {}x{} pixels",
                self.size.0,
                self.size.1,
                size.0,
                size.1
            ));
        }
        self.stream.poll_ended().or_else(|| {
            self.encoder
                .failure()
                .map(|failure| anyhow::anyhow!(failure).context("the video encoder stopped"))
        })
    }
}

/// The format of a stream whose frames are `size`: their encoded size,
/// whatever size the display has in the desktop's layout, in what the
/// encoder produces.
fn stream_format(
    size: (u32, u32),
    settings: &StreamSettings,
    profile: &StreamProfile,
) -> VideoFormat {
    let (width, height) = profile.encoded_size(size.0, size.1);
    let (source_width, source_height) = profile.full_size(size.0, size.1);
    VideoFormat {
        width,
        height,
        source_width,
        source_height,
        frames_per_second: profile.frames_per_second as u16,
        codec: profile.codec,
        pixel_format: profile.pixel_format(),
        bitrate_bits_per_second: settings.bitrate_bits_per_second,
    }
}

/// The frame sizes a stream saw.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Sizes {
    /// The stream's size: its first frame's, or the one already announced.
    stream: Option<(u32, u32)>,
    /// The first size that differed from it.
    changed: Option<(u32, u32)>,
}

impl Sizes {
    /// Whether a frame of `size` belongs to the stream. The first frame
    /// fixes the stream's size; a frame of another size is kept from the
    /// encoder, so nothing is encoded at a size the viewer was not told.
    fn admit(&mut self, size: (u32, u32)) -> bool {
        match self.stream {
            None => {
                self.stream = Some(size);
                true
            }
            Some(stream) if stream == size => true,
            Some(_) => {
                self.changed.get_or_insert(size);
                false
            }
        }
    }
}

/// Stands between a capture and its encoder, letting through only frames of
/// the stream's size.
struct SizeGate {
    sizes: Mutex<Sizes>,
    first: Condvar,
}

impl SizeGate {
    fn new(stream: Option<(u32, u32)>) -> Self {
        Self {
            sizes: Mutex::new(Sizes {
                stream,
                changed: None,
            }),
            first: Condvar::new(),
        }
    }

    fn admit(&self, size: (u32, u32)) -> bool {
        let mut sizes = self.sizes.lock().unwrap_or_else(|e| e.into_inner());
        let first = sizes.stream.is_none();
        let admitted = sizes.admit(size);
        drop(sizes);
        if first {
            self.first.notify_all();
        }
        admitted
    }

    /// The size the frames changed to, once they have.
    fn changed(&self) -> Option<(u32, u32)> {
        self.sizes.lock().unwrap_or_else(|e| e.into_inner()).changed
    }

    /// Fixes the stream's size at `size` unless a frame has fixed it
    /// meanwhile, and returns the stream's size.
    fn assume(&self, size: (u32, u32)) -> (u32, u32) {
        *self
            .sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stream
            .get_or_insert(size)
    }

    /// The stream's size, once the first frame arrives; `None` when none
    /// came within `timeout` and the capture is still running. Fails when
    /// `ended` says the capture stopped.
    fn wait_for_size(
        &self,
        timeout: Duration,
        mut ended: impl FnMut() -> Option<anyhow::Error>,
    ) -> anyhow::Result<Option<(u32, u32)>> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let sizes = self.sizes.lock().unwrap_or_else(|e| e.into_inner());
                let wait = deadline.saturating_duration_since(Instant::now());
                let (sizes, _) = self
                    .first
                    .wait_timeout_while(sizes, wait.min(FIRST_FRAME_POLL), |sizes| {
                        sizes.stream.is_none()
                    })
                    .unwrap_or_else(|e| e.into_inner());
                if sizes.stream.is_some() {
                    return Ok(sizes.stream);
                }
            }
            if let Some(error) = ended() {
                return Err(error.context("the capture stopped before its first frame"));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }
}

/// Captures and encodes one display at a time.
pub(crate) struct LocalScreen {
    backend: Option<Box<dyn Backend>>,
    running: Option<Running>,
    input: Arc<LocalInput>,
}

impl LocalScreen {
    pub(crate) fn new(input: Arc<LocalInput>) -> Self {
        Self {
            backend: None,
            running: None,
            input,
        }
    }

    /// The display server's capture backend, connected once and again after
    /// it fails.
    fn backend(&mut self) -> anyhow::Result<&mut Box<dyn Backend>> {
        if self.backend.is_none() {
            let backend = capture::detect()?;
            tracing::info!(backend = backend.name(), "capturing the session");
            self.backend = Some(backend);
        }
        Ok(self
            .backend
            .as_mut()
            .expect("the backend was just connected"))
    }

    /// The session's displays, without capturing.
    pub(crate) fn displays(&mut self) -> anyhow::Result<Vec<Display>> {
        let outputs = match self.backend()?.outputs() {
            Ok(outputs) => outputs,
            Err(error) => {
                self.backend = None;
                self.backend()?.outputs().context(format!("{error:#}"))?
            }
        };
        Ok(outputs.iter().map(Output::display).collect())
    }

    /// Linux display servers draw nothing the capture could leave out, so
    /// there is no border around the shared display. Viewers don't ask for
    /// one from a Linux device.
    pub(crate) fn set_display_border(&mut self, enabled: bool) -> anyhow::Result<()> {
        if enabled {
            bail!("the border around the viewed monitor is not available on Linux");
        }
        Ok(())
    }

    pub(crate) fn start(
        &mut self,
        display_id: Option<DisplayId>,
        settings: StreamSettings,
        sink: impl Fn(EncodedAccessUnit) + Send + Sync + 'static,
    ) -> anyhow::Result<Started> {
        self.running = None;
        let outputs = match self.backend()?.outputs() {
            Ok(outputs) => outputs,
            Err(error) => {
                // The connection may have gone stale; reconnect once.
                self.backend = None;
                self.backend()?.outputs().context(format!("{error:#}"))?
            }
        };
        let (outputs, virtual_size) = displays_or_virtual(outputs, settings.headless);
        if let Some(size) = virtual_size {
            tracing::info!(
                width = size.width,
                height = size.height,
                "the session has no monitor; adding a virtual one"
            );
        }
        let output = super::display::choose(&outputs, display_id)?;
        let displays: Vec<Display> = outputs.iter().map(Output::display).collect();
        let active_display = output.display();
        self.input
            .controller()?
            .set_active_display(active_display.clone(), displays.clone())?;
        // The format is announced once the first frame tells its size.
        let running = self.capture(output, virtual_size, settings, Arc::new(sink), None)?;
        let format = running.format();
        self.running = Some(running);
        Ok(Started {
            displays,
            active_display,
            format,
            virtual_display: virtual_size.is_some(),
        })
    }

    /// Starts capturing `output`, or a virtual monitor of `virtual_size`;
    /// see [`Running::start`].
    fn capture(
        &mut self,
        output: Output,
        virtual_size: Option<HeadlessResolution>,
        settings: StreamSettings,
        sink: FrameSink,
        announced: Option<((u32, u32), StreamProfile)>,
    ) -> anyhow::Result<Running> {
        let backend = self.backend()?.as_mut();
        let running = Running::start(
            backend,
            output,
            virtual_size,
            settings,
            sink,
            announced,
            FIRST_FRAME_TIMEOUT,
        );
        if running.is_err() {
            self.backend = None;
        }
        running
    }

    pub(crate) fn stop(&mut self) {
        self.running = None;
    }

    /// Stops capture and disconnects from the display server, which removes
    /// any virtual monitor the backend added.
    pub(crate) fn end_session(&mut self) {
        self.running = None;
        self.backend = None;
    }

    /// Stops capture and the encoder while the viewer shows no video. A
    /// Linux session shows nothing else for capture to keep, so this is a
    /// stop; the display server connection stays for the next start.
    pub(crate) fn pause(&mut self) {
        self.stop();
    }

    pub(crate) fn poll_ended(&mut self) -> Option<anyhow::Error> {
        let running = self.running.as_mut()?;
        self.input.set_cursor(running.stream.cursor_shape());
        let error = running.poll_ended()?;
        self.running = None;
        // The display server may have restarted; connect again next time.
        self.backend = None;
        Some(error.context("Linux screen capture stopped"))
    }

    pub(crate) fn request_keyframe(&self) {
        if let Some(running) = &self.running {
            running.encoder.request_keyframe();
        }
    }

    /// Changes the running encoder's bitrate, and the bitrate a capture
    /// restarted for the pointer starts at.
    pub(crate) fn set_bitrate(&mut self, bits_per_second: u32) -> anyhow::Result<()> {
        if let Some(running) = &mut self.running {
            running.settings.bitrate_bits_per_second = bits_per_second.max(1);
            running.encoder.set_bitrate(bits_per_second.max(1));
        }
        Ok(())
    }

    /// Shows or hides the pointer, restarting the capture where the display
    /// server cannot change it on the fly.
    pub(crate) fn set_cursor_capture(&mut self, enabled: bool) {
        let Some(running) = &mut self.running else {
            return;
        };
        if running.settings.capture_cursor == enabled {
            return;
        }
        running.settings.capture_cursor = enabled;
        if running.stream.set_cursor_capture(enabled) {
            return;
        }
        let Some(Running {
            output,
            virtual_size,
            settings,
            size,
            profile,
            sink,
            ..
        }) = self.running.take()
        else {
            return;
        };
        // The restarted capture keeps to the announced format; a frame of
        // another size ends the stream.
        match self.capture(output, virtual_size, settings, sink, Some((size, profile))) {
            Ok(running) => self.running = Some(running),
            Err(error) => {
                tracing::warn!(error = ?error, "could not restart capture for the pointer")
            }
        }
    }
}

/// Keyboard, pointer, clipboard, files, chat and the maintenance controls of
/// this session.
pub(crate) struct LocalInput {
    controller: Arc<Mutex<input::InputController>>,
    /// The remote session's file worker, which announces itself to each
    /// viewer when it starts.
    files: Mutex<Option<meshrmm_file_transfer::TransferSession>>,
    chat: meshrmm_chat::ChatSession,
    keep_awake: Mutex<Option<keep_awake::KeepAwake>>,
    wallpaper: Mutex<wallpaper::Wallpaper>,
    clipboard: Option<Mutex<meshrmm_clipboard::ClipboardSync>>,
    indicator: Mutex<Option<ui::SessionIndicator>>,
    notification: Mutex<Option<ui::Notice>>,
    /// Who uses the keyboard and pointer, in an X11 session.
    pointer: Mutex<Option<pointer::PointerWatch>>,
    cursor: Mutex<CursorShape>,
    /// Whether the annotation warning was logged this session.
    annotations_refused: AtomicBool,
    /// Where a file paste's Ctrl+V goes when the coordinator holds the uinput
    /// descriptors: the channel to the coordinator. Unset in a console Agent,
    /// which injects through its own controller.
    paste_events: Mutex<Option<mpsc::SyncSender<Event>>>,
    /// The session's keyboard layout, for typed text.
    keyboard: Mutex<keyboard::SessionKeyboard>,
}

/// Presses Ctrl+V with the controller, for a console Agent that runs as root
/// and injects input itself.
fn paste_with_controller(
    controller: &Arc<Mutex<input::InputController>>,
) -> meshrmm_file_transfer::PasteShortcut {
    let controller = Arc::clone(controller);
    Box::new(move |display_id| {
        let mut controller = controller
            .lock()
            .map_err(|_| anyhow::anyhow!("input controller lock was poisoned"))?;
        for (scan_code, extended, pressed) in [
            (0x1d, false, true),
            (0x2f, false, true),
            (0x2f, false, false),
            (0x1d, false, false),
        ] {
            controller.apply(RemoteInput::Key {
                display_id,
                scan_code,
                extended,
                pressed,
            })?;
        }
        Ok(())
    })
}

/// Drags files the viewer dropped onto the app at the drop point, on the
/// display the viewer last saw (`meshrmm_file_transfer::linux::drop_files`).
fn drop_on_display(
    controller: &Arc<Mutex<input::InputController>>,
) -> meshrmm_file_transfer::DropFiles {
    let controller = Arc::clone(controller);
    Box::new(move |paths, display_id, x, y| {
        let display = controller
            .lock()
            .map_err(|_| anyhow::anyhow!("input controller lock was poisoned"))?
            .displays()
            .iter()
            .find(|display| display.id == display_id)
            .cloned()
            .context("the drop targeted a display the viewer no longer shows")?;
        meshrmm_file_transfer::linux::drop_files(paths, &display, x, y)
    })
}

impl LocalInput {
    pub(crate) fn new() -> anyhow::Result<Self> {
        wallpaper::restore_interrupted();
        let controller = Arc::new(Mutex::new(input::InputController::new()));
        Ok(Self {
            controller,
            files: Mutex::default(),
            chat: meshrmm_chat::ChatSession::default(),
            keep_awake: Mutex::new(None),
            wallpaper: Mutex::default(),
            clipboard: meshrmm_clipboard::ClipboardSync::new(false)
                .inspect_err(|error| tracing::warn!(%error, "the clipboard is unavailable"))
                .ok()
                .map(Mutex::new),
            indicator: Mutex::default(),
            notification: Mutex::default(),
            cursor: Mutex::new(CursorShape::Default),
            pointer: Mutex::default(),
            annotations_refused: AtomicBool::new(false),
            paste_events: Mutex::default(),
            keyboard: Mutex::default(),
        })
    }

    /// Injects the viewer's input through the session's display server
    /// rather than uinput, for a session whose display server reads no
    /// uinput device: XTEST on X11, Mutter's remote desktop session on GNOME,
    /// and on other Wayland compositors a virtual keyboard and pointer, or
    /// KWin's fake input (`wayland_input.rs`).
    pub(crate) fn inject_into_display_server(&self) {
        let display_server: Box<dyn input::DisplayServerInput> = if capture::x11_session() {
            Box::new(super::xtest::Xtest::new())
        } else if capture::gnome_session() {
            Box::new(capture::MutterInput)
        } else {
            Box::new(super::wayland_input::WaylandInput::new())
        };
        *self.controller.lock().unwrap_or_else(|e| e.into_inner()) =
            input::InputController::through(display_server);
    }

    /// The keys that type the start of `text` in the session's keyboard
    /// layout (`keyboard.rs`).
    pub(crate) fn plan_typing(&self, text: &str) -> KeyPlan {
        self.prepare_input();
        self.keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .plan(text)
    }

    /// The keys that type all of `password` in the session's keyboard
    /// layout, for a screen locker (`keyboard.rs`).
    pub(crate) fn plan_password(&self, password: &str) -> anyhow::Result<KeyPlan> {
        self.prepare_input();
        self.keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .plan_password(password)
    }

    /// Makes the display server's input devices before the session's
    /// keymap is read: the keymap a compositor with no keyboard of its own
    /// sends is the Agent's virtual keyboard's.
    fn prepare_input(&self) {
        if let Err(error) = self
            .controller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prepare()
        {
            tracing::debug!(
                error = format!("{error:#}"),
                "could not make the session's input devices"
            );
        }
    }

    /// Types a planned password into the screen locker of this session,
    /// through its display server, once the coordinator checked the locker:
    /// for a session whose display server reads no uinput device.
    pub(crate) fn type_into_locker(&self, plan: &KeyPlan) -> anyhow::Result<()> {
        self.controller()?.type_into_locker(plan)
    }

    /// Unbinds the spare keys bound for the last plan.
    pub(crate) fn restore_keyboard(&self) {
        self.keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore();
    }

    /// Routes a file paste's Ctrl+V to the coordinator, which holds the uinput
    /// descriptors. A session helper calls this before its session begins;
    /// without it a console Agent presses Ctrl+V through its own controller.
    pub(crate) fn use_coordinator_paste(&self, events: mpsc::SyncSender<Event>) {
        *self.paste_events.lock().unwrap_or_else(|e| e.into_inner()) = Some(events);
    }

    /// The paste shortcut for the current session: through the coordinator
    /// when one holds the descriptors, else through this process's controller.
    fn paste_shortcut(&self) -> meshrmm_file_transfer::PasteShortcut {
        if let Some(events) = self
            .paste_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Box::new(move |display_id| {
                events
                    .send(Event::RequestPaste(display_id))
                    .map_err(|_| anyhow::anyhow!("the coordinator connection closed"))
            });
        }
        paste_with_controller(&self.controller)
    }

    /// Shows the user that a technician connected: the banner when company
    /// policy shows it, and the connection notification once.
    pub(crate) fn begin_session(&self, session: &SessionUi) {
        if capture::x11_session() {
            match pointer::PointerWatch::start() {
                Ok(watch) => *self.pointer.lock().unwrap_or_else(|e| e.into_inner()) = Some(watch),
                Err(error) => tracing::warn!(error = ?error, "could not watch the session's input"),
            }
        }
        *self.files.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(meshrmm_file_transfer::TransferSession::agent(
                self.paste_shortcut(),
                drop_on_display(&self.controller),
            ));
        self.chat
            .set_peer(&meshrmm_protocol::session_viewer_name(&session.viewer_name));
        match ui::SessionIndicator::show(
            &session.viewer_name,
            self.chat.clone(),
            session.show_banner,
        ) {
            Ok(indicator) => {
                *self.indicator.lock().unwrap_or_else(|e| e.into_inner()) = Some(indicator)
            }
            Err(error) => tracing::warn!(error = ?error, "could not show the session banner"),
        }
        if let Some(text) = &session.notification {
            match ui::connection_notification(text) {
                Ok(notice) => {
                    *self.notification.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice)
                }
                Err(error) => {
                    tracing::warn!(error = ?error, "could not show the connection notification")
                }
            }
        }
    }

    fn controller(&self) -> anyhow::Result<std::sync::MutexGuard<'_, input::InputController>> {
        self.controller
            .lock()
            .map_err(|_| anyhow::anyhow!("input controller lock was poisoned"))
    }

    fn clipboard(
        &self,
    ) -> anyhow::Result<std::sync::MutexGuard<'_, meshrmm_clipboard::ClipboardSync>> {
        self.clipboard
            .as_ref()
            .context("the clipboard is unavailable")?
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard lock was poisoned"))
    }

    /// Keeps the pointer's shape while the viewer controls input. While the
    /// user does, the video shows their pointer and the viewer keeps the last
    /// shape.
    fn set_cursor(&self, cursor: CursorShape) {
        if self.viewer_controls_input() {
            *self.cursor.lock().unwrap_or_else(|e| e.into_inner()) = cursor;
        }
    }

    pub(crate) fn input_state(&self) -> InputState {
        InputState {
            cursor: *self.cursor.lock().unwrap_or_else(|e| e.into_inner()),
            viewer_controls_input: self.viewer_controls_input(),
            agent_pointer_display: self.agent_pointer_display(),
            agent_input_blocked: self.controller().is_ok_and(|input| input.blocked()),
            blacked_out: false,
        }
    }

    /// Undoes everything a session changed, for a helper the session left.
    pub(crate) fn end_session(&self) {
        let _ = self.set_agent_input_blocked(false);
        let _ = self.release_all();
        self.restore_keyboard();
        let _ = self.set_prevent_idle_lock(false);
        let _ = self.set_wallpaper_hidden(false);
        self.stop_chat();
        self.files.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.indicator
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.notification
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.annotations_refused.store(false, Ordering::SeqCst);
    }
}

impl LocalInput {
    fn refresh_chat(&self) {
        if let Some(indicator) = &*self.indicator.lock().unwrap_or_else(|e| e.into_inner()) {
            indicator.refresh_chat();
        }
    }
}

/// The tray icon opens the chat window while a session offers chat.
impl super::tray::TrayChat for LocalInput {
    fn chat_available(&self) -> bool {
        self.chat.available()
            && self
                .indicator
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }
    fn open_chat(&self) {
        if let Some(indicator) = &*self.indicator.lock().unwrap_or_else(|e| e.into_inner()) {
            indicator.open_chat();
        }
    }
}

impl ScreenInput for LocalInput {
    fn set_wallpaper_hidden(&self, hidden: bool) -> anyhow::Result<()> {
        self.wallpaper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_hidden(hidden)
    }
    fn set_prevent_idle_lock(&self, enabled: bool) -> anyhow::Result<()> {
        keep_awake::set_enabled(
            &mut self.keep_awake.lock().unwrap_or_else(|e| e.into_inner()),
            enabled,
        )
    }
    /// Linux display servers cannot show a window to the user that capture
    /// leaves out, so there is no blackout.
    fn set_blackout(&self, enabled: bool) -> anyhow::Result<()> {
        if enabled {
            bail!("blacking out the screen is not available on Linux");
        }
        Ok(())
    }
    fn maintenance_state(&self) -> Option<meshrmm_protocol::SessionMessage> {
        Some(meshrmm_protocol::SessionMessage::MaintenanceState {
            agent_input_blocked: self.controller().ok()?.blocked(),
            blacked_out: false,
        })
    }
    fn set_agent_input_blocked(&self, blocked: bool) -> anyhow::Result<()> {
        self.controller()?.set_blocked(blocked)
    }
    fn apply_files(&self, message: meshrmm_protocol::FileMessage) -> anyhow::Result<()> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .context("file transfers need a remote session")?
            .receive(message);
        Ok(())
    }
    fn poll_files(&self) -> Option<meshrmm_protocol::FileMessage> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?
            .poll()
    }
    fn files_ready(&self) -> Arc<tokio::sync::Notify> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or_else(Arc::default, |files| files.outgoing_ready())
    }
    fn apply(&self, input: RemoteInput) -> anyhow::Result<()> {
        if let RemoteInput::TypeText { display_id, text } = &input {
            return layout::type_text(
                text,
                |rest| self.plan_typing(rest),
                |plan| self.controller()?.type_plan(*display_id, &plan),
                || self.restore_keyboard(),
            );
        }
        self.controller()?.apply(input)
    }
    /// Annotations need a window above everything that capture leaves out,
    /// which Linux display servers do not offer.
    fn annotate(&self, annotation: meshrmm_protocol::Annotation) -> anyhow::Result<()> {
        if matches!(annotation, meshrmm_protocol::Annotation::Start { .. })
            && !self.annotations_refused.swap(true, Ordering::SeqCst)
        {
            bail!("drawing on the screen is not available on Linux");
        }
        Ok(())
    }
    fn release_all(&self) -> anyhow::Result<()> {
        self.controller()?.release_all()
    }
    fn cursor_shape(&self) -> CursorShape {
        *self.cursor.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// The display with the user's pointer while they use it, in an X11
    /// session.
    fn agent_pointer_display(&self) -> Option<DisplayId> {
        if self.viewer_controls_input() {
            return None;
        }
        let (x, y) = self
            .pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?
            .position()?;
        super::display::at(self.controller().ok()?.displays(), x, y)
    }
    /// Wayland compositors don't tell whose input moved the pointer, so
    /// there the viewer is always taken to control it.
    fn viewer_controls_input(&self) -> bool {
        self.pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(pointer::PointerWatch::viewer_controls_input)
    }
    fn apply_clipboard(&self, content: ClipboardContent) -> anyhow::Result<()> {
        self.clipboard()?.apply(content)
    }
    fn poll_clipboard(&self) -> anyhow::Result<Option<ClipboardContent>> {
        self.clipboard()?.poll()
    }
    fn start_chat(&self) -> anyhow::Result<()> {
        self.chat.set_available(true);
        self.refresh_chat();
        Ok(())
    }
    fn stop_chat(&self) {
        self.chat.set_available(false);
        self.refresh_chat();
    }
    fn apply_chat(&self, text: String) -> anyhow::Result<()> {
        if self.chat.available() {
            self.chat.receive(text.clone());
            if let Some(indicator) = &*self.indicator.lock().unwrap_or_else(|e| e.into_inner()) {
                indicator.show_message(&text);
            }
        }
        Ok(())
    }
    fn poll_chat(&self) -> anyhow::Result<Option<String>> {
        Ok(self.chat.poll())
    }
    fn chat_ready(&self) -> Arc<tokio::sync::Notify> {
        self.chat.outgoing_ready()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::linux::encoder::{EncoderKind, PixelLayout};
    use meshrmm_protocol::{ChromaMode, Codec, PixelFormat};

    fn settings() -> StreamSettings {
        StreamSettings {
            frames_per_second: 30,
            bitrate_bits_per_second: 2_000_000,
            scale_percent: 100,
            codec: Codec::H264,
            chroma: ChromaMode::Yuv420,
            capture_cursor: true,
            headless: HeadlessResolution::HD,
        }
    }

    /// A display as a Wayland backend enumerates it, in the logical layout.
    fn output(width: u32, height: u32) -> Output {
        Output {
            name: "eDP-1".to_owned(),
            x: 0,
            y: 0,
            width,
            height,
            primary: true,
        }
    }

    fn deliver(sink: &capture::FrameSink, (width, height): (u32, u32)) {
        let data = vec![0x80; width as usize * height as usize * 4];
        sink(&RawFrame {
            data: &data,
            width,
            height,
            stride: width as usize * 4,
            layout: PixelLayout::Bgrx,
            timestamp_us: 1,
        });
    }

    /// A capture backend that delivers frames of the given sizes as the
    /// capture starts, whatever the display's size, as PipeWire does with a
    /// scaled display.
    #[derive(Default)]
    struct Fake {
        frames: Vec<(u32, u32)>,
        /// Why the stream ended, when it ends at once.
        ended: Option<&'static str>,
        /// The capture's sink, for frames sent later.
        sink: Arc<Mutex<Option<capture::FrameSink>>>,
        /// The sizes of the virtual monitors it was asked to add.
        virtual_monitors: Vec<HeadlessResolution>,
    }

    impl Backend for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
            Ok(Vec::new())
        }

        fn start(
            &mut self,
            _output: &Output,
            _settings: CaptureSettings,
            sink: capture::FrameSink,
        ) -> anyhow::Result<Box<dyn Stream>> {
            for &size in &self.frames {
                deliver(&sink, size);
            }
            *self.sink.lock().unwrap() = Some(sink);
            Ok(Box::new(FakeStream { ended: self.ended }))
        }

        /// A virtual monitor delivers frames of its own size.
        fn start_virtual(
            &mut self,
            size: HeadlessResolution,
            _settings: CaptureSettings,
            sink: capture::FrameSink,
        ) -> anyhow::Result<Box<dyn Stream>> {
            self.virtual_monitors.push(size);
            deliver(&sink, (size.width, size.height));
            Ok(Box::new(FakeStream { ended: None }))
        }
    }

    struct FakeStream {
        ended: Option<&'static str>,
    }

    impl Stream for FakeStream {
        fn poll_ended(&mut self) -> Option<anyhow::Error> {
            self.ended.take().map(|reason| anyhow::anyhow!(reason))
        }

        fn set_cursor_capture(&mut self, _enabled: bool) -> bool {
            true
        }
    }

    fn start(
        fake: &mut Fake,
        display: Output,
        size: Option<(u32, u32)>,
        first_frame: Duration,
    ) -> anyhow::Result<Running> {
        Running::start(
            fake,
            display,
            None,
            settings(),
            Arc::new(|_| {}),
            size.map(|size| (size, StreamProfile::software(30, 100))),
            first_frame,
        )
    }

    #[test]
    fn a_session_without_a_monitor_streams_a_virtual_one() {
        let size = HeadlessResolution::new(1366, 768);
        // A session with a monitor shows it.
        let (outputs, virtual_size) = displays_or_virtual(vec![output(1920, 1080)], size);
        assert_eq!((outputs, virtual_size), (vec![output(1920, 1080)], None));
        // One without shows a virtual monitor of the viewer's size.
        let (outputs, virtual_size) = displays_or_virtual(Vec::new(), size);
        assert_eq!(virtual_size, Some(size));
        let display = outputs[0].display();
        assert_eq!(outputs.len(), 1);
        assert_eq!(
            (
                display.name.as_str(),
                display.x,
                display.y,
                display.width,
                display.height
            ),
            (VIRTUAL_DISPLAY, 0, 0, 1366, 768)
        );
        assert!(display.primary);
        // The capture adds it, and the stream has its size.
        let mut fake = Fake::default();
        let running = Running::start(
            &mut fake,
            outputs[0].clone(),
            virtual_size,
            settings(),
            Arc::new(|_| {}),
            None,
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(fake.virtual_monitors, [size]);
        assert_eq!(running.size, (1366, 768));
        assert_eq!(running.virtual_size, Some(size));
    }

    #[test]
    fn the_format_is_the_frames_encoded_size_whatever_the_displays_scale() {
        let software = StreamProfile::software(30, 100);
        // A 3840x2160 panel at 100%, 150% and 200%: its display in the
        // logical layout, and the frames PipeWire delivers.
        for (display, frames) in [
            ((3840, 2160), (3840, 2160)),
            ((2560, 1440), (3840, 2160)),
            ((1920, 1080), (3840, 2160)),
        ] {
            let format = stream_format(frames, &settings(), &software);
            assert_eq!((format.width, format.height), (3840, 2160), "{display:?}");
        }
        // Odd sizes lose a row and a column, and larger than 4K is scaled
        // to fit OpenH264: a 5120x2880 panel at 200% is a 2560x1440 display.
        let format = stream_format((1365, 767), &settings(), &software);
        assert_eq!((format.width, format.height), (1364, 766));
        let format = stream_format((5120, 2880), &settings(), &software);
        assert_eq!((format.width, format.height), (3840, 2160));
        assert_eq!(format.frames_per_second, 30);
        assert_eq!(format.bitrate_bits_per_second, 2_000_000);
        assert_eq!(
            (format.codec, format.pixel_format),
            (Codec::H264, PixelFormat::Nv12)
        );
        // A hardware encoder keeps what it can take, and announces its own
        // codec, chroma and rate.
        let hardware = StreamProfile {
            kind: EncoderKind::Nvenc,
            codec: Codec::H265,
            chroma: ChromaMode::Yuv444,
            frames_per_second: 60,
            max_size: (8192, 8192),
            scale_percent: 100,
        };
        let format = stream_format((5120, 2880), &settings(), &hardware);
        assert_eq!((format.width, format.height), (5120, 2880));
        assert_eq!(format.frames_per_second, 60);
        assert_eq!(
            (format.codec, format.pixel_format),
            (Codec::H265, PixelFormat::Ayuv)
        );
    }

    #[test]
    fn the_first_frame_fixes_the_size_and_another_size_is_kept_from_the_encoder() {
        let mut sizes = Sizes::default();
        assert!(sizes.admit((3840, 2160)));
        assert!(sizes.admit((3840, 2160)));
        // The scale went from 200% to 150% with the stream at 4K, then the
        // resolution changed again.
        assert!(!sizes.admit((2560, 1440)));
        assert!(!sizes.admit((1920, 1080)));
        assert_eq!(
            sizes,
            Sizes {
                stream: Some((3840, 2160)),
                changed: Some((2560, 1440)),
            }
        );
        // A capture started again under an announced size keeps to it.
        let mut restarted = Sizes {
            stream: Some((3840, 2160)),
            changed: None,
        };
        assert!(!restarted.admit((1920, 1080)));
        assert_eq!(restarted.changed, Some((1920, 1080)));
    }

    #[test]
    fn announces_the_size_the_capture_delivers_rather_than_the_displays() {
        // A 640x360 panel at 200% and 150%, and frames of an odd size.
        for (display, frames, announced) in [
            ((320, 180), (640, 360), (640, 360)),
            ((427, 240), (640, 360), (640, 360)),
            ((320, 180), (641, 361), (640, 360)),
        ] {
            let mut fake = Fake {
                frames: vec![frames],
                ..Fake::default()
            };
            let running = start(
                &mut fake,
                output(display.0, display.1),
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let format = running.format();
            assert_eq!((format.width, format.height), announced, "{display:?}");
            // The display keeps its logical size, which input maps onto.
            let shown = running.output.display();
            assert_eq!((shown.width, shown.height), display);
        }
    }

    #[test]
    fn a_capture_without_a_first_frame_starts_at_the_displays_size() {
        // A display that is asleep sends nothing until the technician wakes
        // it, which takes a started stream.
        let wait = Duration::from_millis(200);
        let mut fake = Fake::default();
        let sink = Arc::clone(&fake.sink);
        let mut running = start(&mut fake, output(320, 180), None, wait).unwrap();
        let format = running.format();
        assert_eq!((format.width, format.height), (320, 180));
        // Not scaled: its frames have the display's size and the stream
        // goes on.
        let sink = sink.lock().unwrap().clone().unwrap();
        deliver(&sink, (320, 180));
        assert!(running.poll_ended().is_none());

        // Scaled: the first frame has another size, which ends the stream
        // for a start that announces it.
        let mut fake = Fake::default();
        let sink = Arc::clone(&fake.sink);
        let mut running = start(&mut fake, output(320, 180), None, wait).unwrap();
        let sink = sink.lock().unwrap().clone().unwrap();
        deliver(&sink, (640, 360));
        let error = running
            .poll_ended()
            .expect("the stream went on at a size it did not announce");
        assert!(
            format!("{error:#}").contains("from 320x180 to 640x360"),
            "{error:#}"
        );
    }

    #[test]
    fn a_capture_that_ends_before_its_first_frame_does_not_start() {
        // It says why, without waiting out the time.
        let mut fake = Fake {
            ended: Some("the compositor ended the screencast"),
            ..Fake::default()
        };
        let waited = Instant::now();
        let Err(error) = start(&mut fake, output(320, 180), None, Duration::from_secs(30)) else {
            panic!("a stream started after its capture ended");
        };
        assert!(waited.elapsed() < Duration::from_secs(5));
        assert!(
            format!("{error:#}").contains("the compositor ended the screencast"),
            "{error:#}"
        );
    }

    #[test]
    fn a_size_change_mid_stream_ends_the_stream() {
        let mut fake = Fake {
            frames: vec![(640, 360)],
            ..Fake::default()
        };
        let sink = Arc::clone(&fake.sink);
        let mut running = start(&mut fake, output(320, 180), None, Duration::from_secs(5)).unwrap();
        let sink = sink.lock().unwrap().clone().unwrap();
        deliver(&sink, (640, 360));
        assert!(running.poll_ended().is_none());
        // The user changes the scale and the compositor renegotiates.
        deliver(&sink, (960, 540));
        let error = running
            .poll_ended()
            .expect("the stream went on at a new size");
        assert!(
            format!("{error:#}").contains("from 640x360 to 960x540"),
            "{error:#}"
        );
        let format = running.format();
        assert_eq!((format.width, format.height), (640, 360));
    }

    #[test]
    fn a_capture_started_again_keeps_to_the_announced_size() {
        // As when the pointer setting restarts the capture.
        let mut fake = Fake {
            frames: vec![(960, 540)],
            ..Fake::default()
        };
        let mut running = start(
            &mut fake,
            output(320, 180),
            Some((640, 360)),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(running.poll_ended().is_some());
    }
}
