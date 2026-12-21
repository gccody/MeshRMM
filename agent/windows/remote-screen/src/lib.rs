#![cfg(windows)]

//! Windows.Graphics.Capture + D3D11 + Media Foundation video implementation:
//! hardware encoding, with software H.264 as the final fallback.
//!
//! COM and GPU objects remain on the capture worker thread. Only compressed
//! encoded access units cross the callback boundary.

pub mod background;
mod converter;
mod cursor;
mod desktop;
mod duplication;
mod encoder;
mod layout;
mod refinement;
mod scale;
mod software;

pub use duplication::WindowsDesktopDuplicationStreamer;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use thiserror::Error;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use crate::encoder::VideoEncoder;
use crate::software::{Converter, Encoder, Pipeline, PipelineConfig};

pub type EncodedFrameSink = Arc<dyn Fn(EncodedAccessUnit) + Send + Sync + 'static>;

/// Monotonic microseconds in the same QPC clock domain as capture timestamps.
pub fn monotonic_timestamp_us() -> Result<u64, Error> {
    encoder::performance_counter_us().map_err(Error::Encoder)
}

#[derive(Debug, Clone, Copy)]
pub struct StreamConfig {
    pub frames_per_second: u32,
    pub bitrate_bits_per_second: u32,
    /// The share of each side of the captured picture that is encoded, in
    /// percent: less on a slow network.
    pub scale_percent: u32,
    pub codec: VideoCodec,
    pub pixel_format: VideoPixelFormat,
    pub capture_cursor: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            frames_per_second: 60,
            bitrate_bits_per_second: 12_000_000,
            scale_percent: 100,
            codec: VideoCodec::H264,
            pixel_format: VideoPixelFormat::Yuv420,
            capture_cursor: true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ActiveFormat {
    /// The encoded picture's size.
    pub width: u32,
    pub height: u32,
    /// The captured picture's size, before it was scaled down.
    pub source_width: u32,
    pub source_height: u32,
    pub frames_per_second: u32,
    pub bitrate_bits_per_second: u32,
    pub codec: VideoCodec,
    pub pixel_format: VideoPixelFormat,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoPixelFormat {
    #[default]
    Yuv420,
    Yuv444,
}

impl VideoPixelFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::Yuv420 => "4:2:0",
            Self::Yuv444 => "4:4:4",
        }
    }
}

impl std::fmt::Display for VideoPixelFormat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
        }
    }
}

impl std::fmt::Display for VideoCodec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

/// `width` × `height` scaled to `percent` of each side, rounded down to even
/// sides of at least 2 pixels, as encoders need.
pub(crate) fn scaled_size(width: u32, height: u32, percent: u32) -> (u32, u32) {
    let side = |length: u32| {
        let scaled = u64::from(length) * u64::from(percent.clamp(1, 100)) / 100;
        (u32::try_from(scaled).unwrap_or(u32::MAX) & !1).max(2)
    };
    if percent >= 100 {
        (width, height)
    } else {
        (side(width), side(height))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Reserved synthetic display; distinct from the helper's `None` sentinel.
pub const ALL_MONITORS_ID: u32 = u32::MAX - 1;

pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, Error> {
    // Enumerate physical coordinates before either capture backend starts.
    // A process whose DPI context is already set returns access denied.
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    if let Err(error) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
        && error.code() != windows::Win32::Foundation::E_ACCESSDENIED
    {
        return Err(error.into());
    }
    let mut displays: Vec<DisplayInfo> = Monitor::enumerate()
        .map_err(capture_error)?
        .into_iter()
        .map(display_info)
        .collect::<Result<_, _>>()?;
    if displays.len() > 1 {
        let bounds = layout::desktop_bounds(displays.iter().map(|d| (d.x, d.y, d.width, d.height)))
            .ok_or(Error::InvalidDisplayDimensions)?;
        displays.push(DisplayInfo {
            id: ALL_MONITORS_ID,
            name: "All monitors".into(),
            x: bounds.0,
            y: bounds.1,
            width: bounds.2,
            height: bounds.3,
            primary: false,
        });
    }
    Ok(displays)
}

fn display_info(monitor: Monitor) -> Result<DisplayInfo, Error> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe {
        GetMonitorInfoW(
            windows::Win32::Graphics::Gdi::HMONITOR(monitor.as_raw_hmonitor()),
            &mut info,
        )
    }
    .as_bool()
    {
        return Err(Error::CaptureInitialization(
            windows::core::Error::from_thread().to_string(),
        ));
    }
    let width = u32::try_from(info.rcMonitor.right.saturating_sub(info.rcMonitor.left))
        .map_err(|_| Error::InvalidDisplayDimensions)?;
    let height = u32::try_from(info.rcMonitor.bottom.saturating_sub(info.rcMonitor.top))
        .map_err(|_| Error::InvalidDisplayDimensions)?;
    let id = u32::try_from(monitor.index().map_err(capture_error)?)
        .map_err(|_| Error::InvalidDisplayDimensions)?;
    let name = monitor
        .name()
        .or_else(|_| monitor.device_name())
        .unwrap_or_else(|_| format!("Display {id}"));
    Ok(DisplayInfo {
        id,
        name,
        x: info.rcMonitor.left,
        y: info.rcMonitor.top,
        width,
        height,
        primary: info.dwFlags & 1 != 0,
    })
}

fn capture_error(error: impl std::fmt::Display) -> Error {
    Error::CaptureInitialization(error.to_string())
}

#[derive(Debug)]
pub struct EncodedAccessUnit {
    pub capture_timestamp_us: u64,
    pub encode_complete_timestamp_us: u64,
    pub keyframe: bool,
    pub codec_config: Option<Vec<u8>>,
    pub data: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Windows capture initialization failed: {0}")]
    CaptureInitialization(String),
    #[error("D3D11 video conversion failed: {0}")]
    ColorConversion(#[from] converter::Error),
    #[error("Media Foundation video encoder failed: {0}")]
    Encoder(#[from] encoder::Error),
    #[error("captured display dimensions must be at least 2x2")]
    InvalidDisplayDimensions,
    #[error("capture is already running")]
    AlreadyRunning,
    #[error("capture is not running")]
    NotRunning,
    #[error("Windows Desktop Duplication failed: {0}")]
    DesktopDuplication(String),
}

#[derive(Clone)]
struct CaptureFlags {
    config: StreamConfig,
    format: ActiveFormat,
    sink: EncodedFrameSink,
    controls: Arc<ControlState>,
}

#[derive(Default)]
struct ControlState {
    request_keyframe: AtomicBool,
    capture_cursor: AtomicBool,
    requested_bitrate: AtomicU32,
    runtime_bitrate_disabled: AtomicBool,
}

struct CaptureHandler {
    converter: Converter,
    encoder: Encoder,
    sink: EncodedFrameSink,
    controls: Arc<ControlState>,
    format: ActiveFormat,
    frames_captured: u64,
    frames_encoded: u64,
    frames_rate_limited: u64,
    encoded_bytes: u64,
    stats_started_us: u64,
    logged_first_capture: bool,
    logged_first_conversion: bool,
    logged_first_submission: bool,
    frame_pacer: FramePacer,
}

/// Keeps game and high-refresh desktops from feeding the encoder faster than
/// the negotiated stream rate. Capture APIs may treat their requested update
/// interval as advisory, so the encoder boundary must enforce it as well.
#[derive(Debug)]
struct FramePacer {
    frame_interval_us: u64,
    next_due_us: Option<u64>,
}

impl FramePacer {
    fn new(frames_per_second: u32) -> Self {
        let frames_per_second = u64::from(frames_per_second.max(1));
        Self {
            // Capture timestamps have microsecond precision. Retaining the
            // fractional deadline phase below prevents a 120/144 Hz source
            // from falling well below the requested 60 FPS after rounding.
            frame_interval_us: (1_000_000_u64 / frames_per_second).max(1),
            next_due_us: None,
        }
    }

    fn allow(&mut self, now_us: u64) -> bool {
        if self.next_due_us.is_some_and(|due| now_us < due) {
            return false;
        }
        let next_due_us = self.next_due_us.map_or_else(
            || now_us.saturating_add(self.frame_interval_us),
            |due| due.saturating_add(self.frame_interval_us),
        );
        // Do not catch up with a burst after capture was idle or blocked.
        self.next_due_us = Some(if next_due_us <= now_us {
            now_us.saturating_add(self.frame_interval_us)
        } else {
            next_due_us
        });
        true
    }
}

// Safety: windows-capture constructs and invokes CaptureHandler exclusively on
// its capture worker. The outer handle only posts stop signals; our public
// controls use atomics and never dereference these COM interfaces off-thread.
unsafe impl Send for CaptureHandler {}

impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = CaptureFlags;
    type Error = Error;

    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let CaptureFlags {
            config,
            format,
            sink,
            controls,
        } = context.flags;
        let Pipeline {
            converter,
            encoder,
            frames_per_second,
        } = software::pipeline(
            &context.device,
            &context.device_context,
            &PipelineConfig {
                source: (format.source_width, format.source_height),
                size: (format.width, format.height),
                frames_per_second: format.frames_per_second,
                bitrate_bits_per_second: config.bitrate_bits_per_second,
                codec: config.codec,
                pixel_format: config.pixel_format,
            },
        )?;
        Ok(Self {
            converter,
            encoder,
            sink,
            controls,
            format,
            frames_captured: 0,
            frames_encoded: 0,
            frames_rate_limited: 0,
            encoded_bytes: 0,
            stats_started_us: monotonic_timestamp_us()?,
            logged_first_capture: false,
            logged_first_conversion: false,
            logged_first_submission: false,
            // The format already went out with the requested rate. A
            // software encoder still paces itself to its lower one.
            frame_pacer: FramePacer::new(frames_per_second),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.controls.request_keyframe.swap(false, Ordering::AcqRel) {
            self.encoder.request_keyframe()?;
        }
        let requested_bitrate = self.controls.requested_bitrate.swap(0, Ordering::AcqRel);
        if requested_bitrate != 0
            && let Err(error) = self.encoder.set_bitrate(requested_bitrate)
        {
            // Some hardware MFTs advertise a modifiable bitrate but reject
            // the update at runtime. Keep the current encoder alive: ending
            // this worker makes the transport rebuild the stream and viewer
            // for every adaptive-bitrate attempt.
            tracing::warn!(
                %error,
                bits_per_second = requested_bitrate,
                "encoder rejected a runtime bitrate update; continuing at the previous bitrate"
            );
            self.controls
                .runtime_bitrate_disabled
                .store(true, Ordering::Release);
        }
        let capture_timestamp_us = frame.timestamp()?.Duration.max(0) as u64 / 10;
        let encode_start_us = monotonic_timestamp_us()?;
        let capture_delivery_us = encode_start_us.saturating_sub(capture_timestamp_us);
        self.frames_captured += 1;
        if !self.logged_first_capture {
            self.logged_first_capture = true;
            tracing::info!(capture_delivery_us, "first desktop frame captured on GPU");
        }
        // Poll before converting so a YUV surface is only written when the
        // asynchronous MFT has requested another input. Converting every
        // captured frame would rotate through the fixed surface pool and could
        // overwrite a texture that the encoder was still reading.
        let mut access_units = self.encoder.poll()?;
        if self.encoder.wants_input() && self.frame_pacer.allow(encode_start_us) {
            let yuv = self.converter.convert(frame.as_raw_texture())?;
            if !self.logged_first_conversion {
                self.logged_first_conversion = true;
                tracing::info!(
                    pixel_format = %self.format.pixel_format,
                    "first desktop frame prepared for the encoder"
                );
            }
            let submitted = self.encoder.submit(yuv, capture_timestamp_us)?;
            if !self.logged_first_submission {
                self.logged_first_submission = true;
                tracing::info!(
                    immediate_access_units = submitted.len(),
                    codec = self.format.codec.name(),
                    "first desktop frame submitted to the encoder"
                );
            }
            access_units.extend(submitted);
        } else if self.encoder.wants_input() {
            self.frames_rate_limited += 1;
        }
        for access_unit in access_units {
            self.frames_encoded += 1;
            self.encoded_bytes = self
                .encoded_bytes
                .saturating_add(access_unit.data.len() as u64);
            tracing::trace!(
                capture_delivery_us,
                convert_encode_us = access_unit
                    .encode_complete_timestamp_us
                    .saturating_sub(encode_start_us),
                encoded_bytes = access_unit.data.len(),
                keyframe = access_unit.keyframe,
                "desktop frame encoded"
            );
            (self.sink)(access_unit);
        }
        let now_us = monotonic_timestamp_us()?;
        let elapsed_us = now_us.saturating_sub(self.stats_started_us);
        if elapsed_us >= 2_000_000 {
            let elapsed_seconds = elapsed_us as f64 / 1_000_000.0;
            tracing::info!(
                capture_fps = self.frames_captured as f64 / elapsed_seconds,
                stream_fps = self.frames_encoded as f64 / elapsed_seconds,
                bitrate_bits_per_second = self.encoded_bytes as f64 * 8.0 / elapsed_seconds,
                frames_captured = self.frames_captured,
                frames_encoded = self.frames_encoded,
                frames_rate_limited = self.frames_rate_limited,
                width = self.format.width,
                height = self.format.height,
                codec = self.format.codec.name(),
                "Windows capture/encoder statistics"
            );
            self.frames_captured = 0;
            self.frames_encoded = 0;
            self.frames_rate_limited = 0;
            self.encoded_bytes = 0;
            self.stats_started_us = now_us;
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        tracing::info!("Windows capture source closed");
        Ok(())
    }
}

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self {
        Self::CaptureInitialization(error.to_string())
    }
}

pub struct WindowsScreenStreamer {
    control: Option<CaptureControl<CaptureHandler, Error>>,
    desktop: WindowsDesktopDuplicationStreamer,
    active_format: Option<ActiveFormat>,
    controls: Arc<ControlState>,
}

impl WindowsScreenStreamer {
    pub fn new() -> Self {
        Self {
            control: None,
            desktop: WindowsDesktopDuplicationStreamer::new(),
            active_format: None,
            controls: Arc::new(ControlState::default()),
        }
    }

    pub fn start(
        &mut self,
        config: StreamConfig,
        display_id: u32,
        sink: EncodedFrameSink,
    ) -> Result<ActiveFormat, Error> {
        if self.active_format.is_some() {
            return Err(Error::AlreadyRunning);
        }
        if display_id == ALL_MONITORS_ID {
            let format = self.desktop.start(config, display_id, sink)?;
            self.active_format = Some(format);
            return Ok(format);
        }
        // The static media type already contains this start's bitrate. Do not
        // replay a runtime request left behind by the previous encoder.
        self.controls.requested_bitrate.store(0, Ordering::Release);
        self.controls
            .runtime_bitrate_disabled
            .store(false, Ordering::Release);
        self.controls
            .request_keyframe
            .store(false, Ordering::Release);
        let monitor = Monitor::enumerate()
            .map_err(capture_error)?
            .into_iter()
            .find(|monitor| monitor.index().is_ok_and(|id| id == display_id as usize))
            .ok_or_else(|| {
                Error::CaptureInitialization(format!("display {display_id} is unavailable"))
            })?;
        // NV12 and the hardware codec profiles require even dimensions.
        // Cropping a possible final odd row/column keeps all normal frame
        // traffic on the GPU.
        let width = monitor
            .width()
            .map_err(|error| Error::CaptureInitialization(error.to_string()))?
            & !1;
        let height = monitor
            .height()
            .map_err(|error| Error::CaptureInitialization(error.to_string()))?
            & !1;
        if width < 2 || height < 2 {
            return Err(Error::InvalidDisplayDimensions);
        }
        let (scaled_width, scaled_height) = scaled_size(width, height, config.scale_percent);
        let format = ActiveFormat {
            width: scaled_width,
            height: scaled_height,
            source_width: width,
            source_height: height,
            frames_per_second: config.frames_per_second,
            bitrate_bits_per_second: config.bitrate_bits_per_second,
            codec: config.codec,
            pixel_format: config.pixel_format,
        };
        let settings = Settings::new(
            monitor,
            if config.capture_cursor {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::WithoutCursor
            },
            DrawBorderSettings::Default,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(std::time::Duration::from_secs_f64(
                1.0 / f64::from(config.frames_per_second.max(1)),
            )),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            CaptureFlags {
                config,
                format,
                sink,
                controls: Arc::clone(&self.controls),
            },
        );
        let control = CaptureHandler::start_free_threaded(settings)
            .map_err(|error| Error::CaptureInitialization(error.to_string()))?;
        self.control = Some(control);
        self.active_format = Some(format);
        Ok(format)
    }

    pub fn request_keyframe(&self) -> Result<(), Error> {
        if self.control.is_none() && self.active_format.is_some() {
            return self.desktop.request_keyframe();
        }
        if self.control.is_none() {
            return Err(Error::NotRunning);
        }
        self.controls
            .request_keyframe
            .store(true, Ordering::Release);
        Ok(())
    }

    pub fn set_bitrate(&self, bits_per_second: u32) -> Result<(), Error> {
        if self.control.is_none() && self.active_format.is_some() {
            return self.desktop.set_bitrate(bits_per_second);
        }
        if self.control.is_none() {
            return Err(Error::NotRunning);
        }
        if self
            .controls
            .runtime_bitrate_disabled
            .load(Ordering::Acquire)
        {
            return Ok(());
        }
        self.controls
            .requested_bitrate
            .store(bits_per_second.max(1), Ordering::Release);
        Ok(())
    }

    pub fn active_format(&self) -> Option<ActiveFormat> {
        self.active_format
    }

    pub fn poll_ended(&mut self) -> Option<Result<(), Error>> {
        if self.control.is_none() {
            let result = self.desktop.poll_ended()?;
            self.active_format = None;
            return Some(result);
        }
        if !self.control.as_ref()?.is_finished() {
            return None;
        }
        let control = self.control.take()?;
        self.active_format = None;
        Some(
            control
                .wait()
                .map_err(|error| Error::CaptureInitialization(error.to_string())),
        )
    }

    pub fn stop(&mut self) -> Result<(), Error> {
        self.desktop.stop()?;
        let Some(control) = self.control.take() else {
            self.active_format = None;
            return Ok(());
        };
        self.active_format = None;
        control
            .stop()
            .map_err(|error| Error::CaptureInitialization(error.to_string()))
    }
}

impl Default for WindowsScreenStreamer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsScreenStreamer {
    fn drop(&mut self) {
        if let Some(control) = self.control.take()
            && let Err(error) = control.stop()
        {
            tracing::warn!(error = %error, "failed to stop Windows capture cleanly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FramePacer;

    #[test]
    #[ignore = "requires an interactive multi-monitor Windows desktop and hardware encoder"]
    fn every_display_produces_keyframes_without_capture_restarts() {
        use super::*;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let displays = enumerate_displays().unwrap();
        assert!(
            displays.iter().any(|d| d.height > d.width),
            "connect a portrait display"
        );
        let mut streamer = WindowsDesktopDuplicationStreamer::new();
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for display in &displays {
                let (tx, rx) = mpsc::channel();
                let started = Instant::now();
                let format = streamer
                    .start(
                        StreamConfig {
                            codec,
                            ..StreamConfig::default()
                        },
                        display.id,
                        Arc::new(move |frame| {
                            let _ = tx.send(frame);
                        }),
                    )
                    .unwrap();
                assert_eq!(
                    (format.width, format.height),
                    ((display.width + 1) & !1, (display.height + 1) & !1)
                );
                let frame = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(frame.keyframe && !frame.data.is_empty());
                eprintln!(
                    "{codec:?} {} first_frame_ms={}",
                    display.name,
                    started.elapsed().as_millis()
                );
                // Cross the periodic desktop-layout check while exercising
                // recovery on both moving and completely static desktops.
                for _ in 0..8 {
                    std::thread::sleep(Duration::from_millis(250));
                    assert!(
                        streamer.poll_ended().is_none(),
                        "{} capture restarted",
                        display.name
                    );
                    while rx.try_recv().is_ok() {}
                    streamer.request_keyframe().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(3);
                    loop {
                        let frame = rx
                            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                            .unwrap();
                        if frame.keyframe {
                            break;
                        }
                    }
                }
                streamer.stop().unwrap();
            }
        }
    }

    #[test]
    #[ignore = "requires Windows, at least two monitors, and a hardware video encoder"]
    fn all_monitors_stream_and_switch_back() {
        use super::*;
        use std::sync::mpsc;
        use std::time::Duration;

        let displays = enumerate_displays().unwrap();
        let combined = displays
            .iter()
            .find(|d| d.id == ALL_MONITORS_ID)
            .expect("connect at least two monitors");
        let primary = displays.iter().find(|d| d.primary).unwrap();
        let mut streamer = WindowsScreenStreamer::new();
        for id in [ALL_MONITORS_ID, primary.id, ALL_MONITORS_ID] {
            let (tx, rx) = mpsc::channel();
            let format = streamer
                .start(
                    StreamConfig::default(),
                    id,
                    Arc::new(move |frame| {
                        let _ = tx.send(frame);
                    }),
                )
                .unwrap();
            if id == ALL_MONITORS_ID {
                assert_eq!(
                    (format.width, format.height),
                    (combined.width, combined.height)
                );
            }
            let frame = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(!frame.data.is_empty());
            streamer.request_keyframe().unwrap();
            assert!(streamer.poll_ended().is_none());
            streamer.stop().unwrap();
            assert!(streamer.active_format().is_none());
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and hardware video encoder"]
    fn live_cursor_visibility_updates_without_restarting_capture() {
        use super::*;
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };
        let displays = enumerate_displays().unwrap();
        for display in displays
            .iter()
            .filter(|display| display.primary || display.id == ALL_MONITORS_ID)
        {
            let (tx, rx) = mpsc::channel();
            let mut streamer = WindowsDesktopDuplicationStreamer::new();
            streamer
                .start(
                    StreamConfig::default(),
                    display.id,
                    Arc::new(move |frame| {
                        let _ = tx.send(frame);
                    }),
                )
                .unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            for visible in [false, true, false, true] {
                std::thread::sleep(Duration::from_millis(200));
                while rx.try_recv().is_ok() {}
                let changed_at = monotonic_timestamp_us().unwrap();
                streamer.set_cursor_capture(visible);
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let frame = rx
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap();
                    if frame.capture_timestamp_us >= changed_at {
                        assert!(!frame.data.is_empty());
                        break;
                    }
                }
                assert!(streamer.poll_ended().is_none());
            }
            streamer.stop().unwrap();
        }
    }

    #[test]
    #[ignore = "requires an idle interactive Windows desktop and hardware video encoder"]
    fn static_desktop_refines_after_keyframe_then_goes_quiet() {
        use super::*;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let display = enumerate_displays()
            .unwrap()
            .into_iter()
            .find(|display| display.primary)
            .unwrap();
        let config = StreamConfig {
            // Hide the pointer so its motion cannot mask refinement.
            capture_cursor: false,
            ..StreamConfig::default()
        };
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let (tx, rx) = mpsc::channel();
            let mut streamer = WindowsDesktopDuplicationStreamer::new();
            streamer
                .start(
                    StreamConfig { codec, ..config },
                    display.id,
                    Arc::new(move |frame| {
                        let _ = tx.send((Instant::now(), frame));
                    }),
                )
                .unwrap();
            let (started, first) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(first.keyframe);
            let (mut refining, mut idle) = ((0, 0), (0, 0));
            while let Ok((at, frame)) = rx.recv_timeout(Duration::from_secs(1)) {
                let elapsed = at - started;
                if elapsed > Duration::from_secs(6) {
                    break;
                }
                // Refinement lasts at most 3 seconds after the keyframe.
                let window = if elapsed < Duration::from_secs(1) {
                    &mut refining
                } else if elapsed > Duration::from_secs(4) {
                    &mut idle
                } else {
                    continue;
                };
                window.0 += 1;
                window.1 += frame.data.len();
            }
            streamer.stop().unwrap();
            eprintln!(
                "{codec:?} {}x{} keyframe_bytes={} first_second={refining:?} last_two_seconds={idle:?}",
                display.width,
                display.height,
                first.data.len(),
            );
            // Previously an idle desktop produced only the keyframe.
            assert!(refining.0 >= 20, "{codec:?}: keyframe was not refined");
            // Caret blinks may still arrive, but not a stream-rate refinement.
            assert!(
                idle.0 < config.frames_per_second / 2,
                "{codec:?}: refinement continued on an idle desktop"
            );
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and hardware HEVC encoder; runs for 60 seconds"]
    fn desktop_duplication_survives_repeated_keyframes() {
        use super::*;
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};

        let display_id = Monitor::enumerate().unwrap()[0].index().unwrap() as u32;
        let frames = Arc::new(AtomicU64::new(0));
        let received = Arc::clone(&frames);
        let mut streamer = WindowsDesktopDuplicationStreamer::new();
        streamer
            .start(
                StreamConfig {
                    frames_per_second: 60,
                    bitrate_bits_per_second: 6_000_000,
                    scale_percent: 100,
                    codec: VideoCodec::H265,
                    pixel_format: VideoPixelFormat::Yuv420,
                    capture_cursor: true,
                },
                display_id,
                Arc::new(move |_| {
                    received.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .unwrap();
        for _ in 0..12 {
            let before = frames.load(Ordering::Relaxed);
            streamer.request_keyframe().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                assert!(
                    streamer.poll_ended().is_none(),
                    "capture ended unexpectedly"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(
                frames.load(Ordering::Relaxed) > before,
                "encoder stopped producing frames"
            );
        }
        streamer.stop().unwrap();
    }

    /// Run with the GPU's display adapter disabled, so Windows renders with
    /// the Microsoft Basic Display Adapter.
    #[test]
    #[ignore = "requires an interactive Windows desktop without a GPU video encoder"]
    fn without_a_gpu_encoder_h264_falls_back_to_the_cpu() {
        use super::*;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let display = enumerate_displays()
            .unwrap()
            .into_iter()
            .find(|display| display.primary)
            .unwrap();
        let mut streamer = WindowsDesktopDuplicationStreamer::new();
        // Only H.264 4:2:0 has the software fallback. A disabled GPU's
        // encoder can still be registered, so the error varies.
        let error = streamer
            .start(
                StreamConfig {
                    codec: VideoCodec::H265,
                    ..StreamConfig::default()
                },
                display.id,
                Arc::new(|_| {}),
            )
            .unwrap_err();
        eprintln!("H.265 failed as expected: {error}");
        let (tx, rx) = mpsc::channel();
        let format = streamer
            .start(
                StreamConfig::default(),
                display.id,
                Arc::new(move |frame| {
                    let _ = tx.send(frame);
                }),
            )
            .unwrap();
        assert_eq!(
            format.frames_per_second,
            software::MAX_FRAMES_PER_SECOND,
            "the stream did not fall back to the software encoder"
        );
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first.keyframe && first.codec_config.is_some());
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(500));
            while rx.try_recv().is_ok() {}
            streamer.request_keyframe().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .keyframe
            {}
            assert!(streamer.poll_ended().is_none());
        }
        streamer.stop().unwrap();
        eprintln!(
            "software H.264 {}x{} at {} FPS",
            format.width, format.height, format.frames_per_second
        );
    }

    #[test]
    fn frame_pacer_caps_high_refresh_capture_to_configured_rate() {
        let mut pacer = FramePacer::new(60);
        assert!(pacer.allow(1_000_000));
        assert!(!pacer.allow(1_008_333));
        assert!(pacer.allow(1_016_666));
        assert!(!pacer.allow(1_016_667));
    }

    #[test]
    fn frame_pacer_retains_rate_across_a_144_hz_source() {
        let mut pacer = FramePacer::new(60);
        let submitted = (0..=144).filter(|frame| pacer.allow(frame * 6_944)).count();
        assert!((59..=61).contains(&submitted));
    }

    #[test]
    fn frame_pacer_recovers_without_emitting_a_burst() {
        let mut pacer = FramePacer::new(60);
        assert!(pacer.allow(1_000_000));
        assert!(pacer.allow(2_000_000));
        assert!(!pacer.allow(2_000_001));
    }
}

#[cfg(test)]
mod throughput;
