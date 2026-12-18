//! A login screen's capture from the display controller, read by the root
//! coordinator ([`crate::remote::linux::kms`]), for a login screen whose
//! compositor won't be captured, as GNOME Shell won't at GDM's.
//!
//! The coordinator sends the buffer the screen shows each time the helper
//! asks, at the stream's frame rate, and only when it changed: compositors
//! flip to a new buffer for every frame they draw. A buffer the encoder can
//! import goes to it as a DMA-BUF; otherwise a linear buffer is mapped and
//! read. The pointer, on a plane of its own, is drawn into frames read
//! that way when the viewer wants it, so a frame that shows it is read
//! rather than imported when it can be.
//!
//! A display controller scans out what the panel shows: a monitor GNOME
//! rotates or flips is turned back to the desktop's orientation on the CPU,
//! so only linear buffers of such monitors can be read. GDM blanks its
//! screens after a short idle time; while a capture runs, GNOME's session
//! manager is told the login screen is busy, which keeps them lit and turns
//! on those it blanked.
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use super::{Backend, CaptureSettings, FrameSink, Stream};
use crate::remote::linux::display::Output;
use crate::remote::linux::dmabuf::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_BGRA8888, DRM_FORMAT_BGRX8888,
    DRM_FORMAT_MOD_INVALID, DRM_FORMAT_RGBA8888, DRM_FORMAT_RGBX8888, DRM_FORMAT_XBGR8888,
    DRM_FORMAT_XRGB8888, DmaBufFrame, DmaBufPlane, GpuFrames,
};
use crate::remote::linux::encoder::{PixelLayout, RawFrame};
use crate::remote::linux::kms::{self, CursorInfo, FrameInfo, Reply, Request};

pub(crate) struct Kms {
    /// GNOME's display layout, whose positions the coordinator's input
    /// mapping needs and which the display controller does not know.
    mutter: Option<super::mutter::Mutter>,
}

impl Kms {
    /// Captures GDM's login screen, with Mutter's display layout.
    pub(crate) fn gnome() -> Self {
        Self {
            mutter: super::mutter::Mutter::connect().ok(),
        }
    }

    /// Captures another login screen, such as SDDM's in KWin, with the
    /// layout its compositor tells every Wayland client: it may place and
    /// scale the displays as it likes, and refuse only its capture.
    pub(crate) fn new() -> Self {
        Self { mutter: None }
    }
}

/// Whether the coordinator reads this login screen's display controller.
pub(crate) fn available() -> bool {
    kms::available()
}

impl Backend for Kms {
    fn name(&self) -> &'static str {
        "the display controller (KMS)"
    }

    fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        if let Some(mutter) = &mut self.mutter {
            match mutter.outputs() {
                Ok(outputs) if !outputs.is_empty() => return Ok(outputs),
                Ok(_) => {}
                Err(error) => tracing::debug!(
                    error = format!("{error:#}"),
                    "Mutter did not describe its displays; asking the display controller"
                ),
            }
        } else {
            match super::wayland::Client::connect().map(|client| client.outputs()) {
                Ok(outputs) if !outputs.is_empty() => return Ok(outputs),
                Ok(_) => {}
                Err(error) => tracing::debug!(
                    error = format!("{error:#}"),
                    "the compositor did not describe its displays; asking the display controller"
                ),
            }
        }
        match kms::call(&Request::Outputs)?.0 {
            Reply::Outputs(heads) => {
                let mut x = 0;
                Ok(heads
                    .into_iter()
                    .enumerate()
                    .map(|(index, head)| {
                        let output = Output {
                            name: head.name,
                            x,
                            y: 0,
                            width: head.width,
                            height: head.height,
                            primary: index == 0,
                        };
                        x += head.width as i32;
                        output
                    })
                    .collect())
            }
            Reply::Refused(reason) => bail!("{reason}"),
            reply => bail!("the coordinator answered the displays with {reply:?}"),
        }
    }

    fn start(
        &mut self,
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        let transform = self
            .mutter
            .as_ref()
            .and_then(|mutter| {
                mutter
                    .transforms()
                    .inspect_err(|error| {
                        tracing::debug!(
                            error = format!("{error:#}"),
                            "Mutter did not say how its displays are turned"
                        );
                    })
                    .ok()
            })
            .and_then(|transforms| transforms.get(&output.name).copied())
            .unwrap_or(0);
        let lit = self.mutter.as_ref().and_then(|mutter| {
            mutter
                .keep_lit()
                .inspect_err(|error| {
                    tracing::warn!(
                        error = format!("{error:#}"),
                        "could not keep the login screen lit"
                    );
                })
                .ok()
        });
        let mut stream = KmsStream::start(output, settings, sink, transform, lit)?;
        stream.turn_watch = self.mutter.clone().map(|mutter| TurnWatch {
            mutter,
            connector: output.name.clone(),
            transform,
            checked: Instant::now(),
        });
        Ok(Box::new(stream))
    }
}

struct Shared {
    stopped: AtomicBool,
    capture_cursor: AtomicBool,
    /// Ask for the screen even when it did not change.
    fresh: AtomicBool,
    ended: Mutex<Option<String>>,
}

struct KmsStream {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    turn_watch: Option<TurnWatch>,
}

/// How a display GNOME turns is shown upright: the display controller
/// keeps the buffer's size when the compositor turns the picture in it, so
/// only GNOME says that it did.
struct TurnWatch {
    mutter: super::mutter::Mutter,
    connector: String,
    /// What the stream undoes.
    transform: u32,
    checked: Instant,
}

impl TurnWatch {
    /// Whether GNOME turned the display another way since the stream
    /// started, asked at most once a second.
    fn turned(&mut self) -> Option<u32> {
        if self.checked.elapsed() < TURN_CHECK_INTERVAL {
            return None;
        }
        self.checked = Instant::now();
        let now = self
            .mutter
            .transforms()
            .ok()?
            .get(&self.connector)
            .copied()
            .unwrap_or(0);
        (now != self.transform).then_some(now)
    }
}

/// How often a stream asks GNOME how its display is turned.
const TURN_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long a capture start waits for a blanked screen to light up.
const WAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a screen that went dark is turned on again.
const WAKE_INTERVAL: Duration = Duration::from_secs(2);

impl KmsStream {
    fn start(
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
        transform: u32,
        lit: Option<super::mutter::KeepLit>,
    ) -> anyhow::Result<Self> {
        let shared = Arc::new(Shared {
            stopped: AtomicBool::new(false),
            capture_cursor: AtomicBool::new(settings.capture_cursor),
            fresh: AtomicBool::new(true),
            ended: Mutex::default(),
        });
        // The first frame is read here, so that a display controller the
        // Agent can't read fails the start rather than the stream. A dark
        // screen sends a black picture.
        let mut reader = Reader {
            connector: output.name.clone(),
            size: (output.width, output.height),
            dark_sent: false,
            transform,
            gpu: settings.gpu.clone(),
            sink,
            scratch: Vec::new(),
            turned: Vec::new(),
            shown: None,
            lit,
            woken: None,
        };
        // A screen that was blanked takes a moment to light up.
        let deadline = Instant::now() + WAKE_TIMEOUT;
        while !reader.next(&shared, Instant::now() >= deadline)? {
            std::thread::sleep(Duration::from_millis(100));
        }
        let interval = Duration::from_secs(1) / settings.frames_per_second.max(1);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("meshrmm-kms-capture".into())
            .spawn(move || {
                let shared = thread_shared;
                while !shared.stopped.load(Ordering::SeqCst) {
                    let started = Instant::now();
                    if let Err(error) = reader.next(&shared, true) {
                        *shared.ended.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(format!("{error:#}"));
                        return;
                    }
                    std::thread::sleep(interval.saturating_sub(started.elapsed()));
                }
            })
            .context("could not start the login screen's capture")?;
        tracing::info!(
            connector = output.name,
            transform,
            "capturing the login screen from the display controller"
        );
        Ok(Self {
            shared,
            thread: Some(thread),
            turn_watch: None,
        })
    }
}

impl Stream for KmsStream {
    fn poll_ended(&mut self) -> Option<anyhow::Error> {
        if let Some(reason) = self
            .shared
            .ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return Some(anyhow::anyhow!(reason));
        }
        let watch = self.turn_watch.as_mut()?;
        let now = watch.turned()?;
        Some(anyhow::anyhow!(
            "GNOME turned the login screen's display {} (transform {} to {now}); capturing it again",
            watch.connector,
            watch.transform
        ))
    }

    fn set_cursor_capture(&mut self, enabled: bool) -> bool {
        self.shared.capture_cursor.store(enabled, Ordering::SeqCst);
        self.shared.fresh.store(true, Ordering::SeqCst);
        true
    }
}

impl Drop for KmsStream {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Asks for frames and delivers them.
struct Reader {
    connector: String,
    /// The display's size, for the black picture shown while it is dark.
    size: (u32, u32),
    /// Whether the black picture was sent.
    dark_sent: bool,
    /// How the compositor turned or flipped the picture for the display
    /// (`MetaMonitorTransform`), undone before frames are delivered.
    transform: u32,
    /// Where frames the encoder can import go, until it fails to.
    gpu: Option<GpuFrames>,
    sink: FrameSink,
    /// A copy of the screen, for drawing the pointer into.
    scratch: Vec<u8>,
    /// The screen turned back to the desktop's orientation.
    turned: Vec<u8>,
    /// The buffers last delivered.
    shown: Option<kms::Shown>,
    /// Keeps GNOME's screens lit while the capture runs.
    lit: Option<super::mutter::KeepLit>,
    /// When a dark screen was last turned on.
    woken: Option<Instant>,
}

impl Reader {
    /// Asks for the screen and delivers it. Returns whether a frame came.
    /// A dark screen is turned on; until it lights up, the first request
    /// that may (`dark_frame`) delivers a black picture.
    fn next(&mut self, shared: &Shared, dark_frame: bool) -> anyhow::Result<bool> {
        let cursor = shared.capture_cursor.load(Ordering::SeqCst);
        if shared.fresh.swap(false, Ordering::SeqCst) {
            self.shown = None;
        }
        let (reply, fds) = kms::call(&Request::Frame {
            connector: Some(self.connector.clone()),
            cursor,
            shown: self.shown,
        })?;
        if let Reply::Dark = reply
            && let Some(lit) = &self.lit
            && self
                .woken
                .is_none_or(|woken| woken.elapsed() >= WAKE_INTERVAL)
        {
            self.woken = Some(Instant::now());
            lit.wake();
        }
        match reply {
            // Nothing was ever sent and the screen is dark: a black picture
            // lets the stream start, and the screen's next picture follows.
            Reply::Dark if dark_frame && self.shown.is_none() && !self.dark_sent => {
                self.dark_sent = true;
                let (width, height) = self.size;
                self.scratch.clear();
                self.scratch.resize(width as usize * height as usize * 4, 0);
                (self.sink)(&RawFrame {
                    data: &self.scratch,
                    width,
                    height,
                    stride: width as usize * 4,
                    layout: PixelLayout::Bgrx,
                    timestamp_us: crate::remote::linux::monotonic_timestamp_us(),
                });
                Ok(true)
            }
            Reply::Unchanged | Reply::Dark => Ok(false),
            Reply::Frame(info) => {
                anyhow::ensure!(
                    fds.len() == info.planes.len() + usize::from(info.cursor.is_some()),
                    "the coordinator sent {} descriptors for {} planes",
                    fds.len(),
                    info.planes.len()
                );
                self.deliver(&info, &fds, cursor)?;
                self.shown = Some(info.shown);
                Ok(true)
            }
            Reply::Refused(reason) => {
                bail!("{}: {reason}", crate::remote::linux::UNCAPTURABLE)
            }
            Reply::Outputs(_) => bail!("the coordinator answered a frame with its displays"),
        }
    }

    fn deliver(&mut self, info: &FrameInfo, fds: &[OwnedFd], cursor: bool) -> anyhow::Result<()> {
        let timestamp_us = crate::remote::linux::monotonic_timestamp_us();
        let modifier = info.modifier.unwrap_or(DRM_FORMAT_MOD_INVALID);
        // The encoder takes the buffer as the panel shows it, with no
        // pointer: a turned display, or a pointer the viewer wants drawn
        // in, is read on the CPU instead when the buffer can be mapped.
        let pointer = cursor && info.cursor.is_some();
        let import = self.transform == 0 && !(pointer && info.mappable);
        if import
            && let Some(gpu) = &self.gpu
            && gpu
                .formats
                .iter()
                .any(|format| format.fourcc == info.fourcc && format.modifiers.contains(&modifier))
        {
            let planes: Vec<DmaBufPlane<'_>> = info
                .planes
                .iter()
                .zip(fds)
                .map(|(layout, fd)| DmaBufPlane {
                    fd: fd.as_fd(),
                    offset: layout.offset,
                    stride: layout.pitch,
                })
                .collect();
            let frame = DmaBufFrame {
                fourcc: info.fourcc,
                modifier,
                width: info.width,
                height: info.height,
                planes: &planes,
                timestamp_us,
            };
            if (gpu.sink)(&frame) {
                return Ok(());
            }
            tracing::warn!(
                "the encoder could not import the login screen's buffer; reading it instead"
            );
            self.gpu = None;
        }
        if !info.mappable {
            if self.transform != 0 {
                bail!(
                    "{}: GNOME turns this display (transform {}), and its buffer is laid out for the GPU (modifier {modifier:#x}); the Agent turns only buffers it can read on the CPU",
                    crate::remote::linux::UNCAPTURABLE,
                    self.transform
                );
            }
            bail!(
                "{}: the login screen's buffer is laid out for the GPU (modifier {modifier:#x}) and the encoder can't import it",
                crate::remote::linux::UNCAPTURABLE
            );
        }
        let layout = pixel_layout(info.fourcc).with_context(|| {
            format!(
                "{}: the login screen's pixel format {:#x} is not supported",
                crate::remote::linux::UNCAPTURABLE,
                info.fourcc
            )
        })?;
        anyhow::ensure!(info.planes.len() == 1, "a packed RGB buffer has one plane");
        let plane = info.planes[0];
        let visible = info.visible;
        let (offset, pitch) = (plane.offset as usize, plane.pitch as usize);
        anyhow::ensure!(
            visible.width > 0 && visible.height > 0,
            "the screen shows none of its buffer"
        );
        let start = offset + visible.y as usize * pitch + visible.x as usize * 4;
        let needed = start + (visible.height as usize - 1) * pitch + visible.width as usize * 4;
        let mapping = kms::Mapping::new(fds[0].as_fd(), needed)?;
        let bytes = &mapping.bytes()[start..needed];
        let pointer = info
            .cursor
            .filter(|_| cursor)
            .zip(fds.get(info.planes.len()));
        if pointer.is_none() && self.transform == 0 {
            (self.sink)(&RawFrame {
                data: bytes,
                width: visible.width,
                height: visible.height,
                stride: pitch,
                layout,
                timestamp_us,
            });
            return Ok(());
        }
        let row = visible.width as usize * 4;
        self.scratch.clear();
        for line in 0..visible.height as usize {
            let from = line * pitch;
            self.scratch.extend_from_slice(&bytes[from..from + row]);
        }
        drop(mapping);
        if let Some((pointer, pointer_fd)) = pointer
            && let Err(error) = draw_pointer(
                &mut self.scratch,
                (visible.width, visible.height),
                layout,
                &pointer,
                pointer_fd,
            )
        {
            tracing::debug!(error = format!("{error:#}"), "could not draw the pointer");
        }
        if self.transform == 0 {
            (self.sink)(&RawFrame {
                data: &self.scratch,
                width: visible.width,
                height: visible.height,
                stride: row,
                layout,
                timestamp_us,
            });
            return Ok(());
        }
        let (width, height) = untransform(
            &self.scratch,
            (visible.width, visible.height),
            self.transform,
            &mut self.turned,
        );
        (self.sink)(&RawFrame {
            data: &self.turned,
            width,
            height,
            stride: width as usize * 4,
            layout,
            timestamp_us,
        });
        Ok(())
    }
}

/// Turns `picture`, a tightly packed 32-bit `size` picture of what a
/// display shows, back into the desktop's orientation, into `turned`: the
/// compositor turned and flipped the desktop by `transform`
/// (`MetaMonitorTransform`: 1 to 3 quarter turns counterclockwise, 4 to 7
/// the same after a flip around the vertical axis). Returns its size.
fn untransform(
    picture: &[u8],
    size: (u32, u32),
    transform: u32,
    turned: &mut Vec<u8>,
) -> (u32, u32) {
    let (width, height) = (size.0 as usize, size.1 as usize);
    let quarter_turns = transform % 4;
    let flipped = transform % 8 >= 4;
    // The desktop's size: a quarter turn either way swaps the sides.
    let (out_width, out_height) = if quarter_turns % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    turned.clear();
    turned.resize(out_width * out_height * 4, 0);
    for y in 0..out_height {
        for x in 0..out_width {
            // Where the desktop's (x, y) is on the display: flipped first,
            // then turned counterclockwise, a quarter at a time.
            let (mut sx, mut sy) = (if flipped { out_width - 1 - x } else { x }, y);
            let mut side = out_width;
            let mut other = out_height;
            for _ in 0..quarter_turns {
                (sx, sy) = (sy, side - 1 - sx);
                std::mem::swap(&mut side, &mut other);
            }
            let from = (sy * width + sx) * 4;
            let to = (y * out_width + x) * 4;
            turned[to..to + 4].copy_from_slice(&picture[from..from + 4]);
        }
    }
    (out_width as u32, out_height as u32)
}

/// How a DRM format's 32-bit pixels lie in memory, for the formats read on
/// the CPU. DRM names channels from the most significant byte of a
/// little-endian word, so `XRGB8888` is blue, green, red, unused in memory.
fn pixel_layout(fourcc: u32) -> Option<PixelLayout> {
    match fourcc {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => Some(PixelLayout::Bgrx),
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => Some(PixelLayout::Rgbx),
        DRM_FORMAT_RGBX8888 | DRM_FORMAT_RGBA8888 => Some(PixelLayout::Xbgr),
        DRM_FORMAT_BGRX8888 | DRM_FORMAT_BGRA8888 => Some(PixelLayout::Xrgb),
        _ => None,
    }
}

/// Draws the pointer's plane into `frame`, a tightly packed copy of the
/// screen.
fn draw_pointer(
    frame: &mut [u8],
    size: (u32, u32),
    layout: PixelLayout,
    pointer: &CursorInfo,
    fd: &OwnedFd,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        pointer.fourcc == DRM_FORMAT_ARGB8888 && pointer.mappable,
        "the pointer's buffer can't be read"
    );
    let (offset, pitch) = (
        pointer.layout.offset as usize,
        pointer.layout.pitch as usize,
    );
    anyhow::ensure!(pointer.height > 0 && pitch >= pointer.width as usize * 4);
    let needed = offset + pointer.height as usize * pitch;
    let mapping = kms::Mapping::new(fd.as_fd(), needed)?;
    blend_pointer(
        frame,
        size,
        layout,
        &mapping.bytes()[offset..needed],
        (pointer.width, pointer.height, pitch),
        (pointer.x, pointer.y),
    );
    Ok(())
}

/// Blends a premultiplied `ARGB8888` pointer image of `width`, `height` and
/// `pitch` over `frame` at `at`, clipped to the frame.
fn blend_pointer(
    frame: &mut [u8],
    size: (u32, u32),
    layout: PixelLayout,
    image: &[u8],
    (width, height, pitch): (u32, u32, usize),
    at: (i32, i32),
) {
    let (red, green, blue) = match layout {
        PixelLayout::Bgrx => (2, 1, 0),
        PixelLayout::Rgbx => (0, 1, 2),
        PixelLayout::Xrgb => (1, 2, 3),
        PixelLayout::Xbgr => (3, 2, 1),
    };
    let row = size.0 as usize * 4;
    for line in 0..height as i32 {
        let y = at.1 + line;
        if y < 0 || y >= size.1 as i32 {
            continue;
        }
        for column in 0..width as i32 {
            let x = at.0 + column;
            if x < 0 || x >= size.0 as i32 {
                continue;
            }
            let source = line as usize * pitch + column as usize * 4;
            // ARGB8888 in memory: blue, green, red, alpha.
            let [b, g, r, a] = [
                image[source],
                image[source + 1],
                image[source + 2],
                image[source + 3],
            ];
            if a == 0 && (r, g, b) == (0, 0, 0) {
                continue;
            }
            let pixel = y as usize * row + x as usize * 4;
            let keep = u16::from(255 - a);
            for (channel, value) in [(red, r), (green, g), (blue, b)] {
                let under = u16::from(frame[pixel + channel]);
                frame[pixel + channel] =
                    (u16::from(value) + (under * keep + 127) / 255).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture whose pixels are numbered row by row.
    fn numbered(width: u32, height: u32) -> Vec<u8> {
        (0..width * height)
            .flat_map(|pixel| [pixel as u8, 0, 0, 0])
            .collect()
    }

    fn pixels(turned: &[u8]) -> Vec<u8> {
        turned.chunks(4).map(|pixel| pixel[0]).collect()
    }

    #[test]
    fn a_display_turned_a_quarter_is_shown_upright() {
        // GNOME's transform 1 on a 3x2 panel: the desktop is 2 wide and 3
        // tall, its top along the panel's left edge and its right edge
        // along the panel's top, as a virtio-gpu panel showed GDM.
        //   panel:  0 1 2      desktop:  3 0
        //           3 4 5                4 1
        //                                5 2
        let mut turned = Vec::new();
        let size = untransform(&numbered(3, 2), (3, 2), 1, &mut turned);
        assert_eq!(size, (2, 3));
        assert_eq!(pixels(&turned), [3, 0, 4, 1, 5, 2]);
    }

    #[test]
    fn half_and_three_quarter_turns_undo_their_own() {
        let mut turned = Vec::new();
        assert_eq!(untransform(&numbered(3, 2), (3, 2), 2, &mut turned), (3, 2));
        assert_eq!(pixels(&turned), [5, 4, 3, 2, 1, 0]);
        assert_eq!(untransform(&numbered(3, 2), (3, 2), 3, &mut turned), (2, 3));
        assert_eq!(pixels(&turned), [2, 5, 1, 4, 0, 3]);
        assert_eq!(untransform(&numbered(3, 2), (3, 2), 0, &mut turned), (3, 2));
        assert_eq!(pixels(&turned), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn drm_formats_map_to_their_byte_order() {
        // One pixel with red 0x11, green 0x22, blue 0x33 in each format's
        // little-endian word, read back through the layout's offsets.
        let pixels = [
            (DRM_FORMAT_XRGB8888, 0x0011_2233_u32),
            (DRM_FORMAT_ARGB8888, 0xff11_2233),
            (DRM_FORMAT_XBGR8888, 0x0033_2211),
            (DRM_FORMAT_ABGR8888, 0xff33_2211),
            (DRM_FORMAT_RGBX8888, 0x1122_3300),
            (DRM_FORMAT_RGBA8888, 0x1122_33ff),
            (DRM_FORMAT_BGRX8888, 0x3322_1100),
            (DRM_FORMAT_BGRA8888, 0x3322_11ff),
        ];
        for (fourcc, word) in pixels {
            let bytes = word.to_le_bytes();
            let (red, green, blue) = match pixel_layout(fourcc).unwrap() {
                PixelLayout::Bgrx => (2, 1, 0),
                PixelLayout::Rgbx => (0, 1, 2),
                PixelLayout::Xrgb => (1, 2, 3),
                PixelLayout::Xbgr => (3, 2, 1),
            };
            assert_eq!(
                (bytes[red], bytes[green], bytes[blue]),
                (0x11, 0x22, 0x33),
                "{fourcc:#x}"
            );
        }
        // 10-bit and 16-bit formats are not read on the CPU.
        assert_eq!(pixel_layout(u32::from_le_bytes(*b"XR30")), None);
        assert_eq!(pixel_layout(u32::from_le_bytes(*b"RG16")), None);
    }

    #[test]
    fn the_pointer_is_blended_over_the_screen_and_clipped() {
        // A 3x2 grey screen.
        let mut frame = vec![100_u8; 3 * 2 * 4];
        // A 2x2 pointer: opaque white, transparent, half-transparent black,
        // and half-transparent premultiplied red.
        let image = [
            255, 255, 255, 255, /**/ 0, 0, 0, 0, //
            0, 0, 0, 128, /**/ 0, 0, 128, 128,
        ];
        // Hanging one pixel off the left edge: only its right column shows,
        // at x = 0.
        blend_pointer(
            &mut frame,
            (3, 2),
            PixelLayout::Bgrx,
            &image,
            (2, 2, 8),
            (-1, 0),
        );
        // The transparent pixel left (0, 0) alone.
        assert_eq!(&frame[0..4], &[100, 100, 100, 100]);
        // Premultiplied half red: 128 red plus half the grey.
        assert_eq!(&frame[12..15], &[50, 50, 178]);
        assert_eq!(&frame[4..8], &[100; 4]);

        let mut frame = vec![100_u8; 3 * 2 * 4];
        blend_pointer(
            &mut frame,
            (3, 2),
            PixelLayout::Rgbx,
            &image,
            (2, 2, 8),
            (2, 1),
        );
        // Only the opaque white corner lands, at (2, 1).
        assert_eq!(&frame[20..23], &[255, 255, 255]);
        assert_eq!(&frame[0..20], &[100; 20]);
    }
}
