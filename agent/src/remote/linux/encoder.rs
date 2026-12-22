//! Encoding of captured frames: in hardware with NVENC on NVIDIA GPUs
//! (`nvenc`), H.264 or H.265 in 4:2:0 or 4:4:4, or with VA-API on Intel,
//! AMD and other GPUs (`vaapi`), H.264 or H.265 in 4:2:0, at up to 60 frames
//! a second; otherwise in software with OpenH264, H.264 4:2:0 at up to 30.
//! All are configured like the other platforms' encoders: real time, screen
//! content, no frame reordering and keyframes only on request.
//!
//! Frames are converted to planar YUV with the BT.709 limited-range matrix
//! the Windows software encoder uses: on the CPU, or for a DMA-BUF frame on
//! the GPU (`gpu`). With NVENC or VA-API that keeps the frame in GPU memory
//! from the compositor to the encoder; with OpenH264 the converted planes
//! are read back, which costs a third of reading back the frame and no
//! conversion on the CPU. They are encoded on their own
//! thread, newest first: a frame that arrives while another is
//! being encoded replaces any that is still waiting. After a keyframe, a
//! screen that stops changing is encoded again for a while to sharpen it, as
//! on Windows and macOS (`StaticRefinement`).
//!
//! NVENC is tried first, then VA-API: a computer with an NVIDIA GPU and
//! another uses NVENC, which also encodes 4:4:4. A hardware encoder that
//! fails is not used again by this process for that codec and chroma: H.264
//! 4:2:0 goes on in software, and other profiles end the stream, so the next
//! start tries the other hardware encoder, or offers the viewer another
//! profile.
mod gl;
mod gpu;
mod nvenc;
mod vaapi;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::{ChromaMode, Codec, PixelFormat};
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode,
    SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;

#[path = "../../../windows/remote-screen/src/refinement.rs"]
mod refinement;
use refinement::StaticRefinement;

use super::dmabuf::{DmaBufFormat, DmaBufFrame};

/// The most frames a second any encoder here takes: hardware encoders'.
pub(crate) const MAX_FRAMES_PER_SECOND: u32 = 60;
/// Software encoding keeps to this rate, as on Windows.
const SOFTWARE_FRAMES_PER_SECOND: u32 = 30;
/// OpenH264's largest picture.
const SOFTWARE_MAX_SIZE: (u32, u32) = (3840, 2160);

pub(crate) struct EncodedAccessUnit {
    pub data: Vec<u8>,
    /// Always `None`: both encoders write the parameter sets into each
    /// keyframe.
    pub codec_config: Option<Vec<u8>>,
    pub keyframe: bool,
    pub capture_timestamp_us: u64,
    pub encode_complete_timestamp_us: u64,
}

pub(crate) type FrameSink = Arc<dyn Fn(EncodedAccessUnit) + Send + Sync + 'static>;

/// The byte order of a captured frame's 32-bit pixels, named as the bytes
/// lie in memory; `x` is unused or alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PixelLayout {
    Bgrx,
    Rgbx,
    Xrgb,
    Xbgr,
}

impl PixelLayout {
    /// Byte offsets of red, green and blue in a pixel.
    fn offsets(self) -> (usize, usize, usize) {
        match self {
            Self::Bgrx => (2, 1, 0),
            Self::Rgbx => (0, 1, 2),
            Self::Xrgb => (1, 2, 3),
            Self::Xbgr => (3, 2, 1),
        }
    }
}

/// A captured frame, borrowed from the capture until it is converted.
pub(crate) struct RawFrame<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub layout: PixelLayout,
    pub timestamp_us: u64,
}

impl RawFrame<'_> {
    /// Whether the frame's rows fit in its data.
    fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.stride >= self.width as usize * 4
            && self.data.len() >= self.stride * (self.height as usize - 1) + self.width as usize * 4
    }

    /// Whether the encoder takes the frame: its rows fit and it is at least
    /// two pixels a side.
    pub(crate) fn encodable(&self) -> bool {
        self.valid() && self.width >= 2 && self.height >= 2
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct EncoderSettings {
    pub frames_per_second: u32,
    pub bitrate_bits_per_second: u32,
    /// The share of each side of the captured picture that is encoded, in
    /// percent.
    pub scale_percent: u32,
    pub codec: Codec,
    pub chroma: ChromaMode,
}

/// Which encoder a stream uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncoderKind {
    Nvenc,
    Vaapi,
    OpenH264,
}

/// The hardware encoders, in the order they are tried.
const HARDWARE: [EncoderKind; 2] = [EncoderKind::Nvenc, EncoderKind::Vaapi];

/// The largest and smallest pictures a hardware encoder takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub max: (u32, u32),
    pub min: (u32, u32),
}

/// A hardware encoder's session, opened and checked for the codec and
/// chroma, and initialized once the picture size is known.
enum Hardware {
    Nvenc(nvenc::Session),
    Vaapi(vaapi::Session),
}

impl Hardware {
    fn open(kind: EncoderKind, codec: Codec, chroma: ChromaMode) -> anyhow::Result<Self> {
        match kind {
            EncoderKind::Nvenc => nvenc::Session::open(codec, chroma).map(Self::Nvenc),
            EncoderKind::Vaapi => vaapi::Session::open(codec, chroma).map(Self::Vaapi),
            EncoderKind::OpenH264 => bail!("OpenH264 is not a hardware encoder"),
        }
    }

    fn kind(&self) -> EncoderKind {
        match self {
            Self::Nvenc(_) => EncoderKind::Nvenc,
            Self::Vaapi(_) => EncoderKind::Vaapi,
        }
    }

    fn limits(&self) -> Limits {
        match self {
            Self::Nvenc(session) => session.limits(),
            Self::Vaapi(session) => session.limits(),
        }
    }

    fn initialize(
        &mut self,
        width: u32,
        height: u32,
        frames_per_second: u32,
        bits_per_second: u32,
    ) -> anyhow::Result<()> {
        match self {
            Self::Nvenc(session) => {
                session.initialize(width, height, frames_per_second, bits_per_second)
            }
            Self::Vaapi(session) => {
                session.initialize(width, height, frames_per_second, bits_per_second)
            }
        }
    }

    /// Encodes `picture` into `output`, as a keyframe when `keyframe`.
    /// Returns whether the encoded picture is a keyframe.
    fn encode(
        &mut self,
        picture: &Picture,
        keyframe: bool,
        output: &mut Vec<u8>,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Nvenc(session) => session.encode(picture, keyframe, output),
            Self::Vaapi(session) => session.encode(picture, keyframe, output),
        }
    }

    fn set_bitrate(&mut self, frames_per_second: u32, bits_per_second: u32) -> anyhow::Result<()> {
        match self {
            Self::Nvenc(session) => session.set_bitrate(frames_per_second, bits_per_second),
            Self::Vaapi(session) => session.set_bitrate(frames_per_second, bits_per_second),
        }
    }
}

/// What a started encoder produces, which the stream announces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamProfile {
    pub kind: EncoderKind,
    pub codec: Codec,
    pub chroma: ChromaMode,
    pub frames_per_second: u32,
    /// The largest picture the encoder takes; larger frames are scaled
    /// down to fit.
    pub max_size: (u32, u32),
    /// The share of each side of the fitted picture that is encoded, in
    /// percent: less on a slow network.
    pub scale_percent: u32,
}

impl StreamProfile {
    /// OpenH264's: H.264 4:2:0 at up to 30 frames a second and 3840x2160.
    pub(crate) fn software(frames_per_second: u32, scale_percent: u32) -> Self {
        Self {
            kind: EncoderKind::OpenH264,
            codec: Codec::H264,
            chroma: ChromaMode::Yuv420,
            frames_per_second: frames_per_second.clamp(1, SOFTWARE_FRAMES_PER_SECOND),
            max_size: SOFTWARE_MAX_SIZE,
            scale_percent,
        }
    }

    pub(crate) fn fit(&self) -> PictureFit {
        PictureFit {
            max: self.max_size,
            scale_percent: self.scale_percent,
        }
    }

    /// The size a frame of `width` by `height` is encoded at.
    pub(crate) fn encoded_size(&self, width: u32, height: u32) -> (u32, u32) {
        self.fit().size(width, height)
    }

    /// The size a frame of `width` by `height` would be encoded at, were
    /// the picture not scaled down for the network.
    pub(crate) fn full_size(&self, width: u32, height: u32) -> (u32, u32) {
        encoded_size(width, height, self.max_size)
    }

    pub(crate) fn pixel_format(&self) -> PixelFormat {
        match self.chroma {
            ChromaMode::Yuv420 => PixelFormat::Nv12,
            ChromaMode::Yuv444 => PixelFormat::Ayuv,
        }
    }
}

/// A planar picture with even dimensions, ready to encode: full-size luma,
/// and chroma planes of half its width and height in 4:2:0 and of its full
/// size in 4:4:4. It is in memory, or with `on_device` in GPU memory.
#[derive(Default)]
struct Picture {
    width: usize,
    height: usize,
    chroma: ChromaMode,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    timestamp_us: u64,
    /// GPU memory for pictures converted on the GPU, kept for the next.
    device: Option<DeviceMemory>,
    /// Whether the picture is in `device` rather than the planes.
    on_device: bool,
}

/// A picture's GPU memory, which an encoder reads.
enum DeviceMemory {
    /// Device memory NVENC reads.
    Cuda(nvenc::DevicePicture),
    /// A surface VA-API encodes.
    Surface(vaapi::SurfacePicture),
}

impl Picture {
    /// The picture in NVENC's device memory, when it is there.
    fn cuda(&self) -> Option<&nvenc::DevicePicture> {
        match self.device.as_ref().filter(|_| self.on_device) {
            Some(DeviceMemory::Cuda(device)) => Some(device),
            _ => None,
        }
    }

    /// The picture in a VA-API surface, when it is there.
    fn surface(&self) -> Option<&vaapi::SurfacePicture> {
        match self.device.as_ref().filter(|_| self.on_device) {
            Some(DeviceMemory::Surface(surface)) => Some(surface),
            _ => None,
        }
    }

    /// Brings a picture in GPU memory into the planes, for an encoder that
    /// reads memory.
    fn download(&mut self) -> anyhow::Result<()> {
        if !self.on_device {
            return Ok(());
        }
        let device = self
            .device
            .take()
            .expect("a picture on the device has device memory");
        let downloaded = device.download(self);
        self.device = Some(device);
        downloaded?;
        self.on_device = false;
        Ok(())
    }

    /// The width and height of each chroma plane.
    fn chroma_size(&self) -> (usize, usize) {
        chroma_size(self.width, self.height, self.chroma)
    }
}

fn chroma_size(width: usize, height: usize, chroma: ChromaMode) -> (usize, usize) {
    match chroma {
        ChromaMode::Yuv420 => (width / 2, height / 2),
        ChromaMode::Yuv444 => (width, height),
    }
}

/// The size a display of `width` by `height` is encoded at: cropped by at
/// most a row and a column to even dimensions, and scaled down to fit
/// `max`, the encoder's largest picture, keeping its shape.
fn encoded_size(width: u32, height: u32, (max_width, max_height): (u32, u32)) -> (u32, u32) {
    let (max_width, max_height) = (max_width.max(2), max_height.max(2));
    let (width, height) = if width <= max_width && height <= max_height {
        (width, height)
    } else if u64::from(width) * u64::from(max_height) >= u64::from(height) * u64::from(max_width) {
        (
            max_width,
            (u64::from(height) * u64::from(max_width) / u64::from(width)) as u32,
        )
    } else {
        (
            (u64::from(width) * u64::from(max_height) / u64::from(height)) as u32,
            max_height,
        )
    };
    ((width & !1).max(2), (height & !1).max(2))
}

/// How large a frame is encoded: fitted within the encoder's largest
/// picture, then scaled to a share of each side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureFit {
    pub max: (u32, u32),
    pub scale_percent: u32,
}

impl PictureFit {
    pub(crate) fn size(self, width: u32, height: u32) -> (u32, u32) {
        let (width, height) = encoded_size(width, height, self.max);
        if self.scale_percent >= 100 {
            return (width, height);
        }
        meshrmm_protocol::scaled_picture_size(width, height, self.scale_percent)
    }
}

impl From<(u32, u32)> for PictureFit {
    /// Fitted within `max`, at full scale.
    fn from(max: (u32, u32)) -> Self {
        Self {
            max,
            scale_percent: 100,
        }
    }
}

/// How a frame larger than the picture is sampled: for each picture column
/// and row, the two source pixels around its centre and the second one's
/// weight out of 256. Columns are byte offsets into a row.
struct Scale {
    columns: Vec<(usize, usize, u16)>,
    rows: Vec<(usize, usize, u16)>,
}

impl Scale {
    fn new(frame: &RawFrame<'_>, width: usize, height: usize) -> Self {
        let samples = |source: usize, target: usize| {
            (0..target).map(move |index| {
                // The centre of target pixel `index`, in source pixels times
                // 256, less half a pixel.
                let centre = ((2 * index + 1) * source * 256 / (2 * target)).saturating_sub(128);
                let first = (centre >> 8).min(source - 1);
                (first, (first + 1).min(source - 1), (centre & 255) as u16)
            })
        };
        Self {
            columns: samples(frame.width as usize, width)
                .map(|(left, right, weight)| (left * 4, right * 4, weight))
                .collect(),
            rows: samples(frame.height as usize, height).collect(),
        }
    }

    /// Picture row `row` into `output`, in the frame's pixel layout:
    /// blended down from the two source rows into `between`, then across.
    fn row(&self, frame: &RawFrame<'_>, row: usize, between: &mut [u8], output: &mut [u8]) {
        let (above, below, weight) = self.rows[row];
        let length = between.len();
        let line = |row: usize| &frame.data[row * frame.stride..][..length];
        let source = if weight == 0 {
            line(above)
        } else {
            // Byte by byte in 16 bits, which the products fit, so it
            // vectorizes.
            let keep = 256 - weight;
            for ((out, &first), &second) in between.iter_mut().zip(line(above)).zip(line(below)) {
                *out = ((u16::from(first) * keep + u16::from(second) * weight + 128) >> 8) as u8;
            }
            &*between
        };
        for (out, &(left, right, weight)) in output.chunks_exact_mut(4).zip(&self.columns) {
            let keep = 256 - weight;
            let (left, right) = (&source[left..left + 4], &source[right..right + 4]);
            for byte in 0..4 {
                out[byte] = ((u16::from(left[byte]) * keep + u16::from(right[byte]) * weight + 128)
                    >> 8) as u8;
            }
        }
    }
}

impl Picture {
    /// Converts `frame` at the size `fit` gives it, reusing this picture's
    /// buffers. A larger frame is scaled down bilinearly. Bands of rows are
    /// converted in parallel on `pool`.
    fn convert(
        &mut self,
        frame: &RawFrame<'_>,
        chroma: ChromaMode,
        fit: PictureFit,
        pool: &BandPool,
    ) {
        let (width, height) = fit.size(frame.width, frame.height);
        let (width, height) = (width as usize, height as usize);
        self.width = width;
        self.height = height;
        self.chroma = chroma;
        self.timestamp_us = frame.timestamp_us;
        self.on_device = false;
        let (chroma_width, chroma_height) = self.chroma_size();
        self.y.resize(width * height, 0);
        self.u.resize(chroma_width * chroma_height, 0);
        self.v.resize(chroma_width * chroma_height, 0);
        let scale = ((width, height) != (frame.width as usize & !1, frame.height as usize & !1))
            .then(|| Scale::new(frame, width, height));
        // Pairs of rows, as 4:2:0 needs.
        let band = height.div_ceil(2).div_ceil(pool.threads()) * 2;
        let chroma_band = band * chroma_height / height * chroma_width;
        let bands: Vec<_> = self
            .y
            .chunks_mut(band * width)
            .zip(self.u.chunks_mut(chroma_band))
            .zip(self.v.chunks_mut(chroma_band))
            .map(|band| Mutex::new(Some(band)))
            .collect();
        pool.run(bands.len(), |index| {
            let taken = bands[index]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(((y, u), v)) = taken {
                convert_band(
                    frame,
                    scale.as_ref(),
                    width,
                    index * band,
                    Planes { y, u, v, chroma },
                );
            }
        });
    }
}

/// A band of a picture's rows, in each plane.
struct Planes<'a> {
    y: &'a mut [u8],
    u: &'a mut [u8],
    v: &'a mut [u8],
    chroma: ChromaMode,
}

/// The most threads a picture is converted on.
const MAX_CONVERSION_THREADS: usize = 8;

/// Threads that convert a picture's bands beside the thread submitting it,
/// started once with the encoder rather than for every frame.
struct BandPool {
    shared: Arc<PoolShared>,
    workers: Vec<std::thread::JoinHandle<()>>,
    /// One conversion at a time.
    busy: Mutex<()>,
}

struct PoolShared {
    state: Mutex<PoolState>,
    /// Bands are waiting, or the pool is stopping.
    work: Condvar,
    /// A worker finished a band.
    finished: Condvar,
}

#[derive(Default)]
struct PoolState {
    task: Option<Task>,
    /// The next band to hand out, and how many the task has.
    next: usize,
    bands: usize,
    /// Bands workers have taken and not finished.
    running: usize,
    panicked: bool,
    stopped: bool,
}

/// The band conversion [`BandPool::run`] borrows to its workers.
#[derive(Clone, Copy)]
struct Task(*const (dyn Fn(usize) + Sync + 'static));

// SAFETY: the task is `Sync`, and `run` keeps it alive until every worker
// that took a band of it has finished.
unsafe impl Send for Task {}

impl BandPool {
    /// A pool converting on `threads` threads in all: the caller's and
    /// `threads - 1` workers.
    fn new(threads: usize) -> Self {
        let shared = Arc::new(PoolShared {
            state: Mutex::default(),
            work: Condvar::new(),
            finished: Condvar::new(),
        });
        let workers = (1..threads.clamp(1, MAX_CONVERSION_THREADS))
            .map_while(|_| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name("meshrmm-h264-convert".into())
                    .spawn(move || work(&shared))
                    .ok()
            })
            .collect();
        Self {
            shared,
            workers,
            busy: Mutex::new(()),
        }
    }

    /// One thread for each processor, up to [`MAX_CONVERSION_THREADS`].
    fn for_this_computer() -> Self {
        Self::new(std::thread::available_parallelism().map_or(1, |threads| threads.get()))
    }

    fn threads(&self) -> usize {
        self.workers.len() + 1
    }

    /// Runs `task` for each band from 0 to `bands`, on this thread and the
    /// workers, returning once all have finished.
    fn run(&self, bands: usize, task: impl Fn(usize) + Sync) {
        if self.workers.is_empty() || bands <= 1 {
            (0..bands).for_each(task);
            return;
        }
        let _busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        let borrowed: &(dyn Fn(usize) + Sync) = &task;
        // SAFETY: only the lifetime changes. `Finish` below waits, even
        // while unwinding, until no worker runs the task, and takes it from
        // the state so none can start it after this returns.
        let erased = Task(unsafe {
            std::mem::transmute::<
                *const (dyn Fn(usize) + Sync + '_),
                *const (dyn Fn(usize) + Sync + 'static),
            >(borrowed)
        });
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.task = Some(erased);
            state.next = 0;
            state.bands = bands;
        }
        self.shared.work.notify_all();
        // Withdraws the task when this returns or unwinds.
        let _finish = Finish(&self.shared);
        loop {
            let band = {
                let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.next >= state.bands {
                    break;
                }
                state.next += 1;
                state.next - 1
            };
            task(band);
        }
    }
}

/// Withdraws a [`BandPool::run`]'s task once the workers that took its
/// bands have finished them, and passes on a panic in one.
struct Finish<'a>(&'a PoolShared);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.next = state.bands;
        while state.running > 0 {
            state = self
                .0
                .finished
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.task = None;
        let panicked = std::mem::take(&mut state.panicked);
        drop(state);
        if panicked && !std::thread::panicking() {
            panic!("converting a band of the picture panicked");
        }
    }
}

/// A pool worker: takes bands until the pool stops.
fn work(shared: &PoolShared) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if state.stopped {
            return;
        }
        let Some(task) = state.task.filter(|_| state.next < state.bands) else {
            state = shared.work.wait(state).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let band = state.next;
        state.next += 1;
        state.running += 1;
        drop(state);
        // SAFETY: the task stays alive while `running` counts this band.
        let finished =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { (*task.0)(band) }))
                .is_ok();
        state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.running -= 1;
        state.panicked |= !finished;
        if state.running == 0 {
            shared.finished.notify_all();
        }
    }
}

impl Drop for BandPool {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped = true;
        self.shared.work.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Converts picture rows `first_row` onwards into `planes`, which hold a
/// band of whole rows.
fn convert_band(
    frame: &RawFrame<'_>,
    scale: Option<&Scale>,
    width: usize,
    first_row: usize,
    planes: Planes<'_>,
) {
    let Planes { y, u, v, chroma } = planes;
    let offsets = frame.layout.offsets();
    // The chroma of two rows of pixels.
    let chroma_length = match chroma {
        ChromaMode::Yuv420 => width / 2,
        ChromaMode::Yuv444 => 2 * width,
    };
    // Scaling needs a source row and two picture rows of its own.
    let (mut between, mut lines) = match scale {
        Some(_) => (
            vec![0; frame.width as usize * 4],
            [vec![0; width * 4], vec![0; width * 4]],
        ),
        None => Default::default(),
    };
    let pairs = y
        .chunks_exact_mut(2 * width)
        .zip(u.chunks_exact_mut(chroma_length))
        .zip(v.chunks_exact_mut(chroma_length));
    for (pair, ((y, u), v)) in pairs.enumerate() {
        let row = first_row + pair * 2;
        let source = match scale {
            Some(scale) => {
                let [top, bottom] = &mut lines;
                scale.row(frame, row, &mut between, top);
                scale.row(frame, row + 1, &mut between, bottom);
                [&top[..], &bottom[..]]
            }
            None => [
                &frame.data[row * frame.stride..],
                &frame.data[(row + 1) * frame.stride..],
            ],
        };
        match chroma {
            ChromaMode::Yuv420 => convert_pair(source, offsets, y, u, v),
            ChromaMode::Yuv444 => convert_pair_444(source, offsets, y, u, v),
        }
    }
}

/// Converts two rows of pixels, with red, green and blue at `offsets`, into
/// two rows each of `y`, `u` and `v`.
fn convert_pair_444(
    lines: [&[u8]; 2],
    (red, green, blue): (usize, usize, usize),
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
) {
    let width = y.len() / 2;
    for (line, source) in lines.into_iter().enumerate() {
        let start = line * width;
        let rows = y[start..start + width]
            .iter_mut()
            .zip(&mut u[start..start + width])
            .zip(&mut v[start..start + width]);
        for (((y, u), v), pixel) in rows.zip(source.chunks_exact(4)) {
            let r = i32::from(pixel[red]);
            let g = i32::from(pixel[green]);
            let b = i32::from(pixel[blue]);
            *y = ((47 * r + 157 * g + 16 * b + 128) >> 8) as u8 + 16;
            *u = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128) as u8;
            *v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
        }
    }
}

/// Converts two rows of pixels, with red, green and blue at `offsets`, into
/// two rows of `y` and a row each of `u` and `v`.
fn convert_pair(
    lines: [&[u8]; 2],
    (red, green, blue): (usize, usize, usize),
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
) {
    let width = y.len() / 2;
    for column in (0..width).step_by(2) {
        let (mut sum_r, mut sum_g, mut sum_b) = (0_i32, 0_i32, 0_i32);
        for (line, source) in lines.into_iter().enumerate() {
            for x in [column, column + 1] {
                let pixel = &source[x * 4..x * 4 + 4];
                let r = i32::from(pixel[red]);
                let g = i32::from(pixel[green]);
                let b = i32::from(pixel[blue]);
                y[line * width + x] = ((47 * r + 157 * g + 16 * b + 128) >> 8) as u8 + 16;
                sum_r += r;
                sum_g += g;
                sum_b += b;
            }
        }
        let index = column / 2;
        // The sums are four pixels: shift by two more bits.
        u[index] = (((-26 * sum_r - 87 * sum_g + 112 * sum_b + 512) >> 10) + 128) as u8;
        v[index] = (((112 * sum_r - 102 * sum_g - 10 * sum_b + 512) >> 10) + 128) as u8;
    }
}

#[derive(Default)]
struct State {
    /// The newest converted frame, not encoded yet.
    pending: Option<Picture>,
    /// A spare buffer for the next conversion.
    spare: Option<Picture>,
    keyframe: bool,
    bitrate: Option<u32>,
    stopped: bool,
    failure: Option<String>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Whether the encoder in use reads pictures in GPU memory.
    device_input: AtomicBool,
}

/// The hardware encoders that failed on a codec and chroma in this
/// process; they are not tried for them again.
static HARDWARE_FAILURES: Mutex<Vec<(EncoderKind, Codec, ChromaMode)>> = Mutex::new(Vec::new());

fn hardware_failed(kind: EncoderKind, codec: Codec, chroma: ChromaMode) -> bool {
    HARDWARE_FAILURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(kind, codec, chroma))
}

fn remember_hardware_failure(
    kind: EncoderKind,
    codec: Codec,
    chroma: ChromaMode,
    error: &anyhow::Error,
) {
    tracing::warn!(encoder = ?kind, ?codec, ?chroma, error = ?error, "the hardware encoder failed; this profile will not use it again");
    let mut failures = HARDWARE_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    if !failures.contains(&(kind, codec, chroma)) {
        failures.push((kind, codec, chroma));
    }
}

/// The encoder for `settings`: the first hardware encoder for the codec and
/// chroma, otherwise OpenH264 for H.264 4:2:0. Other profiles fail without
/// hardware, so the stream starts with the next one the viewer takes.
fn choose(settings: &EncoderSettings) -> anyhow::Result<(StreamProfile, Option<Hardware>)> {
    let (codec, chroma) = (settings.codec, settings.chroma);
    let mut reasons = Vec::new();
    for kind in HARDWARE {
        let opened = if hardware_failed(kind, codec, chroma) {
            Err(anyhow::anyhow!("it failed on this profile before"))
        } else {
            Hardware::open(kind, codec, chroma)
        };
        match opened {
            Ok(session) => {
                let profile = StreamProfile {
                    kind,
                    codec,
                    chroma,
                    frames_per_second: settings.frames_per_second.clamp(1, MAX_FRAMES_PER_SECOND),
                    max_size: session.limits().max,
                    scale_percent: settings.scale_percent,
                };
                return Ok((profile, Some(session)));
            }
            Err(error) => reasons.push(format!("{kind:?}: {error:#}")),
        }
    }
    let reasons = reasons.join("; ");
    if codec == Codec::H264 && chroma == ChromaMode::Yuv420 {
        tracing::info!(error = %reasons, "no hardware encoder; encoding in software");
        return Ok((
            StreamProfile::software(settings.frames_per_second, settings.scale_percent),
            None,
        ));
    }
    bail!(
        "no hardware encoder for {codec:?} {chroma:?}, which software encoding does not offer ({reasons})"
    )
}

/// Encodes what a capture submits until it is dropped.
pub(crate) struct VideoEncoder {
    shared: Arc<Shared>,
    profile: StreamProfile,
    pool: BandPool,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Takes DMA-BUF frames, with a GPU that can.
    gpu: Option<Mutex<gpu::GpuInput>>,
    /// The DMA-BUF formats `gpu` imports.
    dmabuf_formats: Option<Arc<[DmaBufFormat]>>,
}

impl VideoEncoder {
    pub(crate) fn start(settings: EncoderSettings, sink: FrameSink) -> anyhow::Result<Self> {
        let (profile, session) = choose(&settings)?;
        Self::start_profile(settings, profile, session, sink)
    }

    /// Starts encoding as `profile` says, with `session` when it is a
    /// hardware encoder's.
    fn start_profile(
        settings: EncoderSettings,
        profile: StreamProfile,
        session: Option<Hardware>,
        sink: FrameSink,
    ) -> anyhow::Result<Self> {
        tracing::info!(
            encoder = ?profile.kind,
            codec = ?profile.codec,
            chroma = ?profile.chroma,
            frames_per_second = profile.frames_per_second,
            "starting the video encoder"
        );
        let gpu = match gpu_input(profile.kind, session.as_ref()) {
            Ok(gpu) => Some(gpu),
            Err(error) => {
                tracing::info!(error = %format!("{error:#}"), "DMA-BUF frames can't be converted on a GPU; frames come through memory");
                None
            }
        };
        let dmabuf_formats = gpu
            .as_ref()
            .map(|gpu| Arc::<[DmaBufFormat]>::from(gpu.formats()));
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            wake: Condvar::new(),
            device_input: AtomicBool::new(session.is_some()),
        });
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("meshrmm-video-encoder".into())
            .spawn(move || {
                if let Err(error) = encode_frames(&worker, settings, profile, session, &sink) {
                    tracing::warn!(error = ?error, "the video encoder stopped");
                    worker
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .failure = Some(format!("{error:#}"));
                }
            })
            .context("could not start the video encoder")?;
        Ok(Self {
            shared,
            profile,
            pool: BandPool::for_this_computer(),
            thread: Some(thread),
            gpu: gpu.map(Mutex::new),
            dmabuf_formats,
        })
    }

    /// An encoder that encodes in software, whatever hardware there is.
    #[cfg(test)]
    pub(crate) fn start_in_software(
        settings: EncoderSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Self> {
        let profile = StreamProfile::software(settings.frames_per_second, settings.scale_percent);
        Self::start_profile(settings, profile, None, sink)
    }

    /// The DMA-BUF formats and modifiers [`submit_dmabuf`](Self::submit_dmabuf)
    /// takes, when it takes any.
    pub(crate) fn dmabuf_formats(&self) -> Option<Arc<[DmaBufFormat]>> {
        self.dmabuf_formats.clone()
    }

    /// Converts a DMA-BUF `frame` and queues it in place of any frame still
    /// waiting: on the GPU, into the GPU memory the encoder reads when it
    /// does, otherwise into memory (`gpu`). Returns `false` when the frame
    /// could not be imported, so the capture should send frames in memory.
    pub(crate) fn submit_dmabuf(&self, frame: &DmaBufFrame<'_>) -> bool {
        let Some(gpu) = &self.gpu else {
            return false;
        };
        if frame.width < 2 || frame.height < 2 {
            return true;
        }
        let mut gpu = gpu.lock().unwrap_or_else(|e| e.into_inner());
        let mut picture = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spare
            .take()
            .unwrap_or_default();
        let submitted = gpu.submit(
            frame,
            &mut picture,
            self.shared.device_input.load(Ordering::SeqCst),
            self.profile.chroma,
            self.profile.fit(),
            &self.pool,
        );
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match submitted {
            Ok(()) => {
                state.spare = state.pending.replace(picture);
                drop(state);
                self.shared.wake.notify_one();
                true
            }
            Err(error) => {
                state.spare = Some(picture);
                drop(state);
                tracing::warn!(error = %format!("{error:#}"), "could not read a DMA-BUF frame back");
                false
            }
        }
    }

    /// What the encoder produces.
    pub(crate) fn profile(&self) -> StreamProfile {
        self.profile
    }

    /// Converts `frame` and queues it in place of any frame still waiting.
    pub(crate) fn submit(&self, frame: &RawFrame<'_>) {
        if !frame.encodable() {
            return;
        }
        let mut picture = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spare
            .take()
            .unwrap_or_default();
        picture.convert(frame, self.profile.chroma, self.profile.fit(), &self.pool);
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.spare = state.pending.replace(picture);
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Makes the next frame a keyframe, encoding the last frame again when
    /// the screen is not changing.
    pub(crate) fn request_keyframe(&self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keyframe = true;
        self.shared.wake.notify_one();
    }

    pub(crate) fn set_bitrate(&self, bits_per_second: u32) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bitrate = Some(bits_per_second.max(1));
        self.shared.wake.notify_one();
    }

    /// Why the encoder stopped, once it has.
    pub(crate) fn failure(&self) -> Option<String> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failure
            .clone()
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn configuration(frames_per_second: u32, bits_per_second: u32) -> EncoderConfig {
    EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bits_per_second))
        .max_frame_rate(FrameRate::from_hz(frames_per_second as f32))
        // Only the viewer asks for keyframes.
        .intra_frame_period(IntraFramePeriod::from_num_frames(0))
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .skip_frames(true)
        // Neither applies to screen content; OpenH264 warns when they are on.
        .adaptive_quantization(false)
        .background_detection(false)
        .num_threads(0)
        .vui(VuiConfig::bt709())
}

/// What takes DMA-BUF frames for an encoder of `kind`: the GPU NVENC
/// encodes on, converting into its device memory; the GPU a VA-API
/// `session` encodes on, converting into its surfaces; otherwise, or when
/// those can't be used, a GPU that converts them into memory.
fn gpu_input(kind: EncoderKind, session: Option<&Hardware>) -> anyhow::Result<gpu::GpuInput> {
    let device = match (kind, session) {
        (EncoderKind::Nvenc, _) => gpu::GpuInput::for_nvenc(),
        (EncoderKind::Vaapi, Some(Hardware::Vaapi(session))) => {
            gpu::GpuInput::for_vaapi(session.surfaces())
        }
        _ => return gpu::GpuInput::for_memory(),
    };
    device.or_else(|error| {
        tracing::info!(error = %format!("{error:#}"), encoder = ?kind, "DMA-BUF frames can't be converted into the encoder's GPU memory; converting them into memory");
        gpu::GpuInput::for_memory()
    })
}

/// An encoder working at one picture size.
enum Engine {
    /// Boxed: OpenH264's encoder is large.
    Software(Box<Encoder>),
    Hardware(Hardware),
}

impl Engine {
    /// Encodes `picture` into `output`. `Some(keyframe)` when it made a
    /// picture, `None` when it skipped this one.
    fn encode(
        &mut self,
        picture: &Picture,
        keyframe: bool,
        output: &mut Vec<u8>,
    ) -> anyhow::Result<Option<bool>> {
        match self {
            Self::Software(encoder) => {
                if keyframe {
                    encoder.force_intra_frame();
                }
                let source = YUVSlices::new(
                    (&picture.y, &picture.u, &picture.v),
                    (picture.width, picture.height),
                    (picture.width, picture.width / 2, picture.width / 2),
                );
                let bitstream = encoder
                    .encode(&source)
                    .context("OpenH264 could not encode a frame")?;
                let frame_type = bitstream.frame_type();
                if matches!(frame_type, FrameType::Skip | FrameType::Invalid) {
                    return Ok(None);
                }
                output.clear();
                bitstream.write_vec(output);
                Ok((!output.is_empty())
                    .then_some(matches!(frame_type, FrameType::IDR | FrameType::I)))
            }
            Self::Hardware(session) => {
                let keyframe = session.encode(picture, keyframe, output)?;
                Ok((!output.is_empty()).then_some(keyframe))
            }
        }
    }

    /// Whether the engine encodes `picture` from where it is in GPU memory.
    fn takes(&self, picture: &Picture) -> bool {
        match self {
            Self::Hardware(Hardware::Nvenc(_)) => picture.cuda().is_some(),
            Self::Hardware(Hardware::Vaapi(session)) => picture
                .surface()
                .is_some_and(|surface| session.takes(surface)),
            Self::Software(_) => false,
        }
    }

    /// Changes the target bitrate without starting a new stream.
    fn set_bitrate(&mut self, frames_per_second: u32, bits_per_second: u32) {
        match self {
            Self::Software(encoder) => set_software_bitrate(encoder, bits_per_second),
            Self::Hardware(session) => {
                if let Err(error) = session.set_bitrate(frames_per_second, bits_per_second) {
                    tracing::warn!(encoder = ?session.kind(), bits_per_second, error = ?error, "the hardware encoder refused a bitrate change");
                }
            }
        }
    }
}

/// How the encoder thread makes an [`Engine`] for each picture size.
struct Engines {
    codec: Codec,
    chroma: ChromaMode,
    /// The hardware encoder in use, until it fails.
    hardware: Option<EncoderKind>,
    /// The session opened when the encoder started, for the first size.
    opened: Option<Hardware>,
}

impl Engines {
    /// Whether OpenH264 can stand in for the hardware encoder on a picture
    /// of `size`.
    fn software_takes(&self, (width, height): (usize, usize)) -> bool {
        self.codec == Codec::H264
            && self.chroma == ChromaMode::Yuv420
            && width as u32 <= SOFTWARE_MAX_SIZE.0
            && height as u32 <= SOFTWARE_MAX_SIZE.1
    }

    fn software(frames_per_second: u32, bits_per_second: u32) -> anyhow::Result<Engine> {
        let encoder = Encoder::with_api_config(
            openh264::OpenH264API::from_source(),
            configuration(frames_per_second, bits_per_second),
        )
        .context("could not create the OpenH264 encoder")?;
        Ok(Engine::Software(Box::new(encoder)))
    }

    /// An engine for pictures of `size`. A hardware encoder that fails is
    /// remembered, and replaced by OpenH264 where it can.
    fn create(
        &mut self,
        size: (usize, usize),
        frames_per_second: u32,
        bits_per_second: u32,
    ) -> anyhow::Result<Engine> {
        let Some(kind) = self.hardware else {
            return Self::software(frames_per_second, bits_per_second);
        };
        let opened = match self.opened.take() {
            Some(session) => Ok(session),
            None => Hardware::open(kind, self.codec, self.chroma),
        };
        let initialized = opened.and_then(|mut session| {
            let limits = session.limits();
            let (width, height) = (size.0 as u32, size.1 as u32);
            if width < limits.min.0 || height < limits.min.1 {
                // Smaller than the hardware encodes: no fault of the GPU's.
                return Ok(Err(session));
            }
            session.initialize(width, height, frames_per_second, bits_per_second)?;
            Ok(Ok(session))
        });
        match initialized {
            Ok(Ok(session)) => Ok(Engine::Hardware(session)),
            Ok(Err(_)) if self.software_takes(size) => {
                self.hardware = None;
                Self::software(frames_per_second, bits_per_second)
            }
            Ok(Err(session)) => bail!(
                "the picture is {}x{}, smaller than {kind:?} encodes ({}x{})",
                size.0,
                size.1,
                session.limits().min.0,
                session.limits().min.1
            ),
            Err(error) => {
                remember_hardware_failure(kind, self.codec, self.chroma, &error);
                if !self.software_takes(size) {
                    return Err(error.context(format!("{kind:?} could not start")));
                }
                self.hardware = None;
                Self::software(frames_per_second, bits_per_second)
            }
        }
    }
}

fn encode_frames(
    shared: &Shared,
    settings: EncoderSettings,
    profile: StreamProfile,
    session: Option<Hardware>,
    sink: &FrameSink,
) -> anyhow::Result<()> {
    let mut frames_per_second = profile.frames_per_second;
    let mut interval = Duration::from_secs(1) / frames_per_second;
    let mut bits_per_second = settings.bitrate_bits_per_second.max(1);
    let mut engines = Engines {
        codec: profile.codec,
        chroma: profile.chroma,
        hardware: session.as_ref().map(Hardware::kind),
        opened: session,
    };
    let mut engine: Option<(Engine, (usize, usize))> = None;
    let mut refinement = StaticRefinement::new(0, 0, frames_per_second, bits_per_second);
    let mut last = Picture::default();
    let mut next_frame = Instant::now();
    let mut output = Vec::new();
    // A keyframe the encoder owes the viewer after it changed engine.
    let mut owed_keyframe = false;
    loop {
        let (picture, keyframe, bitrate) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.stopped {
                    return Ok(());
                }
                let now = Instant::now();
                // With no new frame, the last one is encoded again for a
                // keyframe or to refine it.
                let ready = state.pending.is_some()
                    || ((state.keyframe || owed_keyframe || refinement.pending())
                        && last.width > 0);
                if ready && now >= next_frame {
                    break;
                }
                state = if ready {
                    shared
                        .wake
                        .wait_timeout(state, next_frame - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                } else {
                    shared.wake.wait(state).unwrap_or_else(|e| e.into_inner())
                };
            }
            let keyframe =
                std::mem::take(&mut state.keyframe) || std::mem::take(&mut owed_keyframe);
            let picture = state.pending.take();
            (picture, keyframe, state.bitrate.take())
        };
        let started = Instant::now();
        next_frame = started + interval;
        let refining = picture.is_none() && !keyframe;
        if let Some(picture) = picture {
            let previous = std::mem::replace(&mut last, picture);
            shared.state.lock().unwrap_or_else(|e| e.into_inner()).spare = Some(previous);
        } else {
            // The screen has not changed since: this is how it looks now.
            last.timestamp_us = super::monotonic_timestamp_us();
        }
        let size = (last.width, last.height);
        if engine.as_ref().is_none_or(|(_, encoded)| *encoded != size) {
            // Close a hardware session before opening the next.
            drop(engine.take());
            let created = engines.create(size, frames_per_second, bits_per_second)?;
            if matches!(created, Engine::Software(_))
                && frames_per_second > SOFTWARE_FRAMES_PER_SECOND
            {
                frames_per_second = SOFTWARE_FRAMES_PER_SECOND;
                interval = Duration::from_secs(1) / frames_per_second;
            }
            engine = Some((created, size));
            refinement = StaticRefinement::new(
                size.0 as u32,
                size.1 as u32,
                frames_per_second,
                bits_per_second,
            );
        }
        let (current, _) = engine.as_mut().expect("the engine was just created");
        // A hardware encoder reads the GPU memory DMA-BUF frames are
        // converted into for it.
        let reads_device = matches!(current, Engine::Hardware(_));
        shared.device_input.store(reads_device, Ordering::SeqCst);
        if last.on_device && !current.takes(&last) {
            last.download()
                .context("could not copy a picture from the GPU")?;
        }
        if let Some(bitrate) = bitrate
            && bitrate != bits_per_second
        {
            bits_per_second = bitrate;
            current.set_bitrate(frames_per_second, bits_per_second);
            refinement.set_bitrate(bits_per_second);
        }
        if refining {
            refinement.refined();
        }
        let encoded = match current.encode(&last, keyframe, &mut output) {
            Ok(encoded) => encoded,
            Err(error) if matches!(current, Engine::Hardware(_)) => {
                let kind = match current {
                    Engine::Hardware(session) => session.kind(),
                    Engine::Software(_) => unreachable!("matched a hardware engine"),
                };
                // Drop the session before anything else uses the GPU.
                engine = None;
                remember_hardware_failure(kind, profile.codec, profile.chroma, &error);
                if !engines.software_takes(size) {
                    return Err(error.context(format!("{kind:?} stopped")));
                }
                engines.hardware = None;
                owed_keyframe = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(encoded_keyframe) = encoded else {
            continue;
        };
        refinement.encoded(encoded_keyframe);
        sink(EncodedAccessUnit {
            data: output.clone(),
            codec_config: None,
            keyframe: encoded_keyframe,
            capture_timestamp_us: last.timestamp_us,
            encode_complete_timestamp_us: super::monotonic_timestamp_us(),
        });
    }
}

/// Changes OpenH264's target bitrate without starting a new stream.
fn set_software_bitrate(encoder: &mut Encoder, bits_per_second: u32) {
    let mut info = openh264_sys2::SBitrateInfo {
        iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
        iBitrate: bits_per_second.min(i32::MAX as u32) as i32,
    };
    // SAFETY: ENCODER_OPTION_BITRATE takes an SBitrateInfo, which outlives
    // the call; the encoder is initialized.
    let result = unsafe {
        encoder.raw_api().set_option(
            openh264_sys2::ENCODER_OPTION_BITRATE,
            (&raw mut info).cast(),
        )
    };
    if result != 0 {
        tracing::warn!(bits_per_second, result, "OpenH264 refused a bitrate change");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When [`frame`]'s frames were captured, unlike the ones the encoder
    /// repeats, which count as captured when they are.
    const FRAME_TIMESTAMP_US: u64 = 7;

    fn frame(data: &[u8], width: u32, height: u32, layout: PixelLayout) -> RawFrame<'_> {
        RawFrame {
            data,
            width,
            height,
            stride: width as usize * 4,
            layout,
            timestamp_us: FRAME_TIMESTAMP_US,
        }
    }

    /// The conversion as it was before the pool: on threads started for
    /// each frame.
    fn convert_on_new_threads(
        frame: &RawFrame<'_>,
        chroma: ChromaMode,
        fit: PictureFit,
    ) -> Picture {
        let mut picture = Picture::default();
        let (width, height) = fit.size(frame.width, frame.height);
        let (width, height) = (width as usize, height as usize);
        picture.width = width;
        picture.height = height;
        let (chroma_width, chroma_height) = chroma_size(width, height, chroma);
        picture.y.resize(width * height, 0);
        picture.u.resize(chroma_width * chroma_height, 0);
        picture.v.resize(chroma_width * chroma_height, 0);
        let scale = ((width, height) != (frame.width as usize & !1, frame.height as usize & !1))
            .then(|| Scale::new(frame, width, height));
        let threads = std::thread::available_parallelism().map_or(1, |threads| threads.get());
        let band = height.div_ceil(2).div_ceil(threads.clamp(1, 8)) * 2;
        let chroma_band = band * chroma_height / height * chroma_width;
        std::thread::scope(|scope| {
            let mut bands = picture
                .y
                .chunks_mut(band * width)
                .zip(picture.u.chunks_mut(chroma_band))
                .zip(picture.v.chunks_mut(chroma_band))
                .enumerate()
                .map(|(index, ((y, u), v))| {
                    let scale = scale.as_ref();
                    move || {
                        let planes = Planes { y, u, v, chroma };
                        convert_band(frame, scale, width, index * band, planes)
                    }
                });
            let first = bands.next();
            for convert in bands {
                scope.spawn(convert);
            }
            if let Some(mut convert) = first {
                convert();
            }
        });
        picture
    }

    #[test]
    fn the_pool_converts_exactly_as_threads_per_frame_did() {
        let mut seed = 0x2545_f491_u32;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        };
        let pools: Vec<BandPool> = [1, 3, 4, 8].map(BandPool::new).into();
        let mut picture = Picture::default();
        // Even and odd sizes, heights that do and don't split evenly into
        // 1 to 8 bands, and sizes that are scaled down.
        for (width, height, stride) in [
            (2, 2, 8),
            (3, 3, 12),
            (16, 16, 64),
            (34, 10, 140),
            (65, 17, 300),
            (640, 480, 2560),
            (1366, 768, 5464),
            (1920, 1080, 7680),
            (4097, 30, 16388),
            (7680, 26, 30720),
        ] {
            let data: Vec<u8> = (0..stride * height).map(|_| random()).collect();
            for (layout, chroma, max) in [
                (PixelLayout::Bgrx, ChromaMode::Yuv420, SOFTWARE_MAX_SIZE),
                (PixelLayout::Xrgb, ChromaMode::Yuv420, SOFTWARE_MAX_SIZE),
                (PixelLayout::Rgbx, ChromaMode::Yuv420, SOFTWARE_MAX_SIZE),
                (PixelLayout::Bgrx, ChromaMode::Yuv444, SOFTWARE_MAX_SIZE),
                (PixelLayout::Xbgr, ChromaMode::Yuv444, (4096, 4096)),
                (PixelLayout::Rgbx, ChromaMode::Yuv420, (8192, 8192)),
            ] {
                let frame = RawFrame {
                    data: &data,
                    width: width as u32,
                    height: height as u32,
                    stride,
                    layout,
                    timestamp_us: 7,
                };
                let expected = convert_on_new_threads(&frame, chroma, max.into());
                for pool in &pools {
                    // Whatever a band leaves out stays wrong.
                    for plane in [&mut picture.y, &mut picture.u, &mut picture.v] {
                        plane.iter_mut().for_each(|byte| *byte = !*byte);
                    }
                    picture.convert(&frame, chroma, max.into(), pool);
                    let size = (picture.width, picture.height);
                    let label = format!(
                        "{width}x{height} {layout:?} {chroma:?} on {}",
                        pool.threads()
                    );
                    assert_eq!(size, (expected.width, expected.height), "{label}");
                    assert!(picture.y == expected.y, "{label}: luma differs");
                    assert!(picture.u == expected.u, "{label}: blue differs");
                    assert!(picture.v == expected.v, "{label}: red differs");
                }
            }
        }
    }

    #[test]
    fn frames_are_converted_on_threads_started_once() {
        let pool = BandPool::new(4);
        let threads = Mutex::new(std::collections::HashSet::new());
        for _ in 0..50 {
            pool.run(4, |_| {
                threads.lock().unwrap().insert(std::thread::current().id());
            });
        }
        let threads = threads.into_inner().unwrap();
        assert!(threads.len() <= 4, "{} threads", threads.len());
        assert!(threads.contains(&std::thread::current().id()));
        // A panic in a band reaches the caller, and the pool still works.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.run(8, |band| assert_ne!(band, 5));
        }));
        assert!(panicked.is_err());
        let count = std::sync::atomic::AtomicUsize::new(0);
        pool.run(8, |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(count.into_inner(), 8);
    }

    #[test]
    fn converts_with_the_bt709_limited_range_matrix() {
        let white = vec![255_u8; 2 * 2 * 4];
        let pool = BandPool::new(4);
        let mut picture = Picture::default();
        picture.convert(
            &frame(&white, 2, 2, PixelLayout::Bgrx),
            ChromaMode::Yuv420,
            SOFTWARE_MAX_SIZE.into(),
            &pool,
        );
        assert_eq!(picture.y, [235; 4]);
        // The Windows encoder's rounding gives white this blue difference too.
        assert_eq!((picture.u[0], picture.v[0]), (127, 128));
        // Pure red in each layout.
        for (layout, pixel) in [
            (PixelLayout::Bgrx, [0, 0, 255, 0]),
            (PixelLayout::Rgbx, [255, 0, 0, 0]),
            (PixelLayout::Xrgb, [0, 255, 0, 0]),
            (PixelLayout::Xbgr, [0, 0, 0, 255]),
        ] {
            let red = pixel.repeat(4);
            picture.convert(
                &frame(&red, 2, 2, layout),
                ChromaMode::Yuv420,
                SOFTWARE_MAX_SIZE.into(),
                &pool,
            );
            assert_eq!(picture.y[0], 63, "{layout:?}");
            assert_eq!((picture.u[0], picture.v[0]), (102, 240), "{layout:?}");
        }
    }

    #[test]
    fn odd_sizes_are_cropped_and_short_data_is_refused() {
        let data = vec![0_u8; 3 * 3 * 4];
        let pool = BandPool::new(4);
        let mut picture = Picture::default();
        picture.convert(
            &frame(&data, 3, 3, PixelLayout::Bgrx),
            ChromaMode::Yuv420,
            SOFTWARE_MAX_SIZE.into(),
            &pool,
        );
        assert_eq!((picture.width, picture.height), (2, 2));
        assert!(frame(&data, 3, 3, PixelLayout::Bgrx).valid());
        assert!(!frame(&data[..20], 3, 3, PixelLayout::Bgrx).valid());
    }

    #[test]
    fn displays_larger_than_4k_are_scaled_to_fit_keeping_their_shape() {
        assert_eq!(encoded_size(1920, 1080, SOFTWARE_MAX_SIZE), (1920, 1080));
        assert_eq!(encoded_size(3840, 2160, SOFTWARE_MAX_SIZE), (3840, 2160));
        assert_eq!(encoded_size(5120, 2880, SOFTWARE_MAX_SIZE), (3840, 2160));
        assert_eq!(encoded_size(7680, 4320, SOFTWARE_MAX_SIZE), (3840, 2160));
        // 16:10 is held by its height, an ultrawide by its width.
        assert_eq!(encoded_size(3840, 2400, SOFTWARE_MAX_SIZE), (3456, 2160));
        assert_eq!(encoded_size(5120, 1440, SOFTWARE_MAX_SIZE), (3840, 1080));
        assert_eq!(encoded_size(2160, 3840, SOFTWARE_MAX_SIZE), (1214, 2160));
        assert_eq!(encoded_size(40_000, 3, SOFTWARE_MAX_SIZE), (3840, 2));
    }

    #[test]
    fn scaling_down_averages_the_pixels_it_covers() {
        // Black and white columns, at twice the width that fits.
        let (width, height) = (7680_u32, 8_u32);
        let mut data = vec![0_u8; width as usize * height as usize * 4];
        for (index, pixel) in data.chunks_exact_mut(4).enumerate() {
            if index % 2 == 1 {
                pixel.copy_from_slice(&[255; 4]);
            }
        }
        let pool = BandPool::new(4);
        let mut picture = Picture::default();
        picture.convert(
            &frame(&data, width, height, PixelLayout::Bgrx),
            ChromaMode::Yuv420,
            SOFTWARE_MAX_SIZE.into(),
            &pool,
        );
        assert_eq!((picture.width, picture.height), (3840, 4));
        assert!(
            picture.y.iter().all(|&luma| (125..=126).contains(&luma)),
            "every pixel is mid gray"
        );
        // A white left half stays white and a black right half black, apart
        // from the column on the edge.
        for (index, pixel) in data.chunks_exact_mut(4).enumerate() {
            let white = (index % width as usize) < width as usize / 2;
            pixel.copy_from_slice(&[if white { 255 } else { 0 }; 4]);
        }
        picture.convert(
            &frame(&data, width, height, PixelLayout::Bgrx),
            ChromaMode::Yuv420,
            SOFTWARE_MAX_SIZE.into(),
            &pool,
        );
        assert_eq!(picture.y[0], 235);
        assert_eq!(picture.y[1918], 235);
        assert_eq!(picture.y[1921], 16);
        assert_eq!(picture.y[3839], 16);
    }

    #[test]
    fn converts_4_4_4_without_subsampling() {
        // A red pixel beside a blue one, over a white one beside a black one.
        let pixels = [[0, 0, 255, 0], [255, 0, 0, 0], [255; 4], [0; 4]].concat();
        let pool = BandPool::new(2);
        let mut picture = Picture::default();
        let max = SOFTWARE_MAX_SIZE;
        let frame = frame(&pixels, 2, 2, PixelLayout::Bgrx);
        picture.convert(&frame, ChromaMode::Yuv444, max.into(), &pool);
        assert_eq!(picture.chroma_size(), (2, 2));
        assert_eq!(picture.y, [63, 32, 235, 16]);
        // White's blue difference rounds as in 4:2:0.
        assert_eq!(picture.u, [102, 240, 127, 128]);
        assert_eq!(picture.v, [240, 118, 128, 128]);
        // 4:2:0 averages the same four pixels into one.
        picture.convert(&frame, ChromaMode::Yuv420, max.into(), &pool);
        assert_eq!(picture.chroma_size(), (1, 1));
        assert_eq!(picture.y, [63, 32, 235, 16]);
        assert_eq!((picture.u.len(), picture.v.len()), (1, 1));
    }

    #[test]
    fn hardware_encoders_keep_pictures_larger_than_4k() {
        // NVENC's usual limits: 4096 for H.264, 8192 for H.265.
        assert_eq!(encoded_size(5120, 2880, (8192, 8192)), (5120, 2880));
        assert_eq!(encoded_size(7680, 4320, (8192, 8192)), (7680, 4320));
        assert_eq!(encoded_size(5120, 2880, (4096, 4096)), (4096, 2304));
        assert_eq!(encoded_size(2160, 3840, (4096, 4096)), (2160, 3840));
        assert_eq!(encoded_size(10240, 4320, (8192, 8192)), (8192, 3456));
        let software = StreamProfile::software(60, 100);
        assert_eq!(software.frames_per_second, 30);
        assert_eq!(software.encoded_size(5120, 2880), (3840, 2160));
        assert_eq!(software.pixel_format(), PixelFormat::Nv12);
    }

    fn settings(codec: Codec, chroma: ChromaMode, frames_per_second: u32) -> EncoderSettings {
        EncoderSettings {
            frames_per_second,
            bitrate_bits_per_second: 12_000_000,
            scale_percent: 100,
            codec,
            chroma,
        }
    }

    fn collect() -> (FrameSink, std::sync::mpsc::Receiver<EncodedAccessUnit>) {
        let (sender, units) = std::sync::mpsc::channel();
        let sink: FrameSink = Arc::new(move |unit| {
            let _ = sender.send(unit);
        });
        (sink, units)
    }

    /// Something like a desktop: smooth colour with sharp detail, which
    /// moves with `step`.
    fn desktop(width: usize, height: usize, step: usize) -> Vec<u8> {
        let mut data = vec![0_u8; width * height * 4];
        for (index, pixel) in data.chunks_exact_mut(4).enumerate() {
            let (x, y) = (index % width + step * 8, index / width);
            let text = if (x / 3 + y / 5) % 7 == 0 { 0 } else { 255 };
            pixel.copy_from_slice(&[
                (x * 255 / width.max(1)) as u8,
                (y * 255 / height.max(1)) as u8,
                if y % 40 < 20 { text } else { 90 },
                0,
            ]);
        }
        data
    }

    /// Sends a frame, lets it be refined, asks for a keyframe and changes the
    /// bitrate, as a session does; returns everything encoded, in order.
    fn exercise(encoder: &VideoEncoder, width: usize, height: usize) -> Vec<EncodedAccessUnit> {
        let mut units = Vec::new();
        let data = desktop(width, height, 0);
        let receive = |timeout| -> Option<EncodedAccessUnit> {
            RECEIVER.with(|receiver| {
                receiver
                    .borrow()
                    .as_ref()
                    .and_then(|receiver| receiver.recv_timeout(timeout).ok())
            })
        };
        encoder.submit(&frame(
            &data,
            width as u32,
            height as u32,
            PixelLayout::Bgrx,
        ));
        let first = receive(Duration::from_secs(5)).expect("a first frame");
        assert!(first.keyframe);
        assert_eq!(&first.data[..4], &[0, 0, 0, 1]);
        assert_eq!(first.capture_timestamp_us, FRAME_TIMESTAMP_US);
        units.push(first);
        // The unchanged frame is refined for a bounded time: 250 ms to 3 s,
        // by the picture's size and the bitrate; OpenH264 may skip a frame.
        let mut refinement = StaticRefinement::new(
            width as u32,
            height as u32,
            encoder.profile().frames_per_second,
            settings(Codec::H264, ChromaMode::Yuv420, 30).bitrate_bits_per_second,
        );
        refinement.encoded(true);
        let expected =
            std::iter::from_fn(|| refinement.pending().then(|| refinement.refined())).count();
        let refined =
            std::iter::from_fn(|| receive(Duration::from_millis(500))).collect::<Vec<_>>();
        assert!(
            (expected.saturating_sub(1)..=expected).contains(&refined.len()),
            "{} refined frames, not {expected}",
            refined.len()
        );
        assert!(refined.iter().all(|unit| !unit.keyframe));
        units.extend(refined);
        encoder.request_keyframe();
        let again = receive(Duration::from_secs(5)).expect("a keyframe");
        assert!(
            again.keyframe,
            "a requested keyframe repeats the last frame"
        );
        units.push(again);
        encoder.set_bitrate(500_000);
        let moved = desktop(width, height, 1);
        encoder.submit(&frame(
            &moved,
            width as u32,
            height as u32,
            PixelLayout::Bgrx,
        ));
        let next = receive(Duration::from_secs(5)).expect("a frame after the change");
        assert!(!next.keyframe);
        units.push(next);
        // Let refinement after the requested keyframe run out.
        units.extend(std::iter::from_fn(|| receive(Duration::from_millis(500))));
        assert!(encoder.failure().is_none(), "{:?}", encoder.failure());
        units
    }

    thread_local! {
        /// Where [`exercise`] reads this test's encoded frames from.
        static RECEIVER: std::cell::RefCell<Option<std::sync::mpsc::Receiver<EncodedAccessUnit>>> =
            const { std::cell::RefCell::new(None) };
    }

    fn start(
        settings: EncoderSettings,
        profile: Option<StreamProfile>,
    ) -> anyhow::Result<VideoEncoder> {
        let (sink, units) = collect();
        RECEIVER.with(|receiver| *receiver.borrow_mut() = Some(units));
        match profile {
            Some(profile) => VideoEncoder::start_profile(settings, profile, None, sink),
            None => VideoEncoder::start(settings, sink),
        }
    }

    #[test]
    fn encodes_a_keyframe_then_answers_keyframe_requests() {
        let settings = settings(Codec::H264, ChromaMode::Yuv420, 30);
        let encoder = start(settings, Some(StreamProfile::software(30, 100))).unwrap();
        assert_eq!(encoder.profile().kind, EncoderKind::OpenH264);
        exercise(&encoder, 320, 240);
    }

    /// Decodes an H.264 stream as the Linux viewer does, with OpenH264.
    /// Returns each picture's size and its luma plane.
    fn decode_like_the_linux_viewer(units: &[EncodedAccessUnit]) -> Vec<((usize, usize), Vec<u8>)> {
        use openh264::formats::YUVSource;
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let mut pictures = Vec::new();
        for unit in units {
            if let Some(decoded) = decoder.decode(&unit.data).unwrap() {
                let (width, height) = decoded.dimensions();
                let (stride, _, _) = decoded.strides();
                let luma = decoded
                    .y()
                    .chunks(stride)
                    .take(height)
                    .flat_map(|row| &row[..width])
                    .copied()
                    .collect();
                pictures.push(((width, height), luma));
            }
        }
        pictures
    }

    /// The mean difference between two luma planes.
    fn mean_difference(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let total: u64 = a
            .iter()
            .zip(b)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum();
        total as f64 / a.len() as f64
    }

    /// An encoder started on the hardware encoder `kind`, when this
    /// computer has one for the codec and chroma; tests that need one pass
    /// without.
    fn start_hardware(kind: EncoderKind, settings: EncoderSettings) -> Option<VideoEncoder> {
        let session = match Hardware::open(kind, settings.codec, settings.chroma) {
            Ok(session) => session,
            Err(error) => {
                eprintln!(
                    "skipped {kind:?} {:?} {:?}: {error:#}",
                    settings.codec, settings.chroma
                );
                return None;
            }
        };
        let profile = StreamProfile {
            kind,
            codec: settings.codec,
            chroma: settings.chroma,
            frames_per_second: settings.frames_per_second.clamp(1, MAX_FRAMES_PER_SECOND),
            max_size: session.limits().max,
            scale_percent: settings.scale_percent,
        };
        let (sink, units) = collect();
        RECEIVER.with(|receiver| *receiver.borrow_mut() = Some(units));
        Some(VideoEncoder::start_profile(settings, profile, Some(session), sink).unwrap())
    }

    #[test]
    fn without_hardware_only_h264_4_2_0_starts_in_software() {
        // Any of them starting in hardware shows that this computer has some.
        // One failing to doesn't show that it has none: a GPU refuses a
        // session while other tests and programs hold all it allows.
        let in_hardware = |encoder: &VideoEncoder| {
            let kind = encoder.profile().kind;
            let hardware = kind != EncoderKind::OpenH264;
            if hardware {
                eprintln!("skipped: this computer has {kind:?}");
            }
            hardware
        };
        let encoder = start(settings(Codec::H264, ChromaMode::Yuv420, 60), None).unwrap();
        if in_hardware(&encoder) {
            return;
        }
        assert_eq!(encoder.profile(), StreamProfile::software(60, 100));
        for (codec, chroma) in [
            (Codec::H265, ChromaMode::Yuv420),
            (Codec::H265, ChromaMode::Yuv444),
            (Codec::H264, ChromaMode::Yuv444),
        ] {
            if let Ok(encoder) = start(settings(codec, chroma, 60), None) {
                if in_hardware(&encoder) {
                    return;
                }
                panic!("{codec:?} {chroma:?} started in software");
            }
        }
    }

    #[test]
    fn hardware_streams_h264_the_linux_viewer_decodes() {
        for kind in HARDWARE {
            hardware_streams_h264(kind);
        }
    }

    fn hardware_streams_h264(kind: EncoderKind) {
        let Some(encoder) = start_hardware(kind, settings(Codec::H264, ChromaMode::Yuv420, 60))
        else {
            return;
        };
        let profile = encoder.profile();
        assert_eq!(profile.frames_per_second, 60);
        let (width, height) = (1920, 1080);
        let units = exercise(&encoder, width, height);
        let pictures = decode_like_the_linux_viewer(&units);
        assert_eq!(pictures.len(), units.len(), "every frame decodes");
        assert!(pictures.iter().all(|(size, _)| *size == (width, height)));
        // The keyframe looks like what was captured.
        let mut expected = Picture::default();
        let data = desktop(width, height, 0);
        expected.convert(
            &frame(&data, width as u32, height as u32, PixelLayout::Bgrx),
            ChromaMode::Yuv420,
            profile.fit(),
            &BandPool::new(4),
        );
        let difference = mean_difference(&pictures[0].1, &expected.y);
        assert!(
            difference < 12.0,
            "{kind:?}: the keyframe differs by {difference}"
        );
    }

    #[test]
    fn hardware_changes_the_h264_bitrate_live() {
        for kind in HARDWARE {
            hardware_changes_the_bitrate(kind);
        }
    }

    fn hardware_changes_the_bitrate(kind: EncoderKind) {
        let (width, height) = (640, 360);
        // Frames that change everywhere, in a range the quantizer can trade
        // against the bitrate.
        let frames: Vec<Vec<u8>> = {
            let mut seed = 0x9e37_79b9_u32;
            (0..60)
                .map(|step| {
                    let mut data = desktop(width, height, step);
                    for byte in &mut data {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        *byte = byte.wrapping_add((seed % 24) as u8);
                    }
                    data
                })
                .collect()
        };
        // The average size of the P-frames a session encodes `frames` into.
        let average = |encoder: &VideoEncoder, frames: &[Vec<u8>]| {
            let mut sizes = Vec::new();
            for data in frames {
                encoder.submit(&frame(data, width as u32, height as u32, PixelLayout::Bgrx));
                // A frame submitted late finds the one before it encoded again
                // to refine it. Those aren't measured: taken for the frames
                // submitted, they would leave some from before a bitrate
                // change to be measured after it.
                let unit = RECEIVER.with(|receiver| {
                    let receiver = receiver.borrow();
                    let receiver = receiver.as_ref().unwrap();
                    loop {
                        let unit = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
                        if unit.capture_timestamp_us == FRAME_TIMESTAMP_US {
                            break unit;
                        }
                    }
                });
                if !unit.keyframe {
                    sizes.push(unit.data.len());
                }
            }
            sizes.iter().sum::<usize>() / sizes.len().max(1)
        };
        let mut high = settings(Codec::H264, ChromaMode::Yuv420, 60);
        high.bitrate_bits_per_second = 20_000_000;
        let Some(encoder) = start_hardware(kind, high) else {
            return;
        };
        let before = average(&encoder, &frames[..30]);
        encoder.set_bitrate(2_000_000);
        // Rate control needs a few frames to settle at the new rate.
        average(&encoder, &frames[30..35]);
        let after = average(&encoder, &frames[35..]);
        assert!(encoder.failure().is_none(), "{:?}", encoder.failure());
        drop(encoder);
        let mut low = high;
        low.bitrate_bits_per_second = 2_000_000;
        let Some(encoder) = start_hardware(kind, low) else {
            return;
        };
        average(&encoder, &frames[..35]);
        let started_low = average(&encoder, &frames[35..]);
        eprintln!(
            "{kind:?}: {before} bytes a frame at 20 Mbit/s, {after} after the change to 2, {started_low} started at 2"
        );
        assert!(
            after * 3 < before,
            "{kind:?}: {after} bytes a frame after the change, {before} before"
        );
        assert!(
            after < started_low * 3 / 2 && started_low < after * 3 / 2,
            "{kind:?}: {after} bytes a frame after the change, {started_low} started at that rate"
        );
    }

    /// What ffmpeg reads from an Annex B stream.
    struct Read {
        /// What ffprobe says of the stream.
        probe: String,
        /// How many frames decode without an error.
        frames: usize,
        /// The first picture's planes, one after the other.
        first: Vec<u8>,
    }

    /// What ffmpeg reads from `units`; `None` without ffmpeg.
    fn ffmpeg_reads(codec: Codec, chroma: ChromaMode, units: &[EncodedAccessUnit]) -> Option<Read> {
        use std::process::Command;
        let format = match codec {
            Codec::H264 => "h264",
            Codec::H265 => "hevc",
        };
        let path = std::env::temp_dir().join(format!(
            "meshrmm-encoded-{}-{format}.bin",
            std::process::id()
        ));
        let stream: Vec<u8> = units.iter().flat_map(|unit| unit.data.clone()).collect();
        std::fs::write(&path, stream).unwrap();
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-f", format, "-show_entries"])
            .arg("stream=codec_name,profile,width,height,pix_fmt,color_space,color_range")
            .args(["-of", "compact=p=0"])
            .arg(&path)
            .output()
            .ok()?;
        let decode = Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-f", format, "-i"])
            .arg(&path)
            .args(["-f", "framemd5", "-"])
            .output()
            .ok()?;
        let first = Command::new("ffmpeg")
            .args(["-v", "error", "-f", format, "-i"])
            .arg(&path)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt"])
            .arg(match chroma {
                ChromaMode::Yuv420 => "yuv420p",
                ChromaMode::Yuv444 => "yuv444p",
            })
            .arg("-")
            .output()
            .ok()?;
        let _ = std::fs::remove_file(&path);
        assert!(
            decode.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
        let frames = String::from_utf8_lossy(&decode.stdout)
            .lines()
            .filter(|line| !line.starts_with('#'))
            .count();
        Some(Read {
            probe: String::from_utf8_lossy(&probe.stdout).trim().to_owned(),
            frames,
            first: first.stdout,
        })
    }

    #[test]
    fn hardware_streams_what_ffmpeg_decodes() {
        for kind in HARDWARE {
            hardware_streams_what_ffmpeg_decodes_on(kind);
        }
    }

    /// H.264 and H.265 in each chroma the GPU encodes, BT.709 as the stream
    /// says.
    fn hardware_streams_what_ffmpeg_decodes_on(kind: EncoderKind) {
        for (codec, chroma, width, height, expected) in [
            (
                Codec::H264,
                ChromaMode::Yuv420,
                1920,
                1080,
                "codec_name=h264|profile=High|width=1920|height=1080|pix_fmt=yuv420p|color_range=tv|color_space=bt709",
            ),
            (
                Codec::H265,
                ChromaMode::Yuv420,
                1920,
                1080,
                "codec_name=hevc|profile=Main|width=1920|height=1080|pix_fmt=yuv420p|color_range=tv|color_space=bt709",
            ),
            (
                Codec::H265,
                ChromaMode::Yuv444,
                1920,
                1080,
                "codec_name=hevc|profile=Rext|width=1920|height=1080|pix_fmt=yuv444p|color_range=tv|color_space=bt709",
            ),
            (
                Codec::H264,
                ChromaMode::Yuv444,
                1920,
                1080,
                "codec_name=h264|profile=High 4:4:4 Predictive|width=1920|height=1080|pix_fmt=yuv444p|color_range=tv|color_space=bt709",
            ),
            // Larger than 4K, which H.265 keeps.
            (
                Codec::H265,
                ChromaMode::Yuv420,
                5120,
                2880,
                "codec_name=hevc|profile=Main|width=5120|height=2880|pix_fmt=yuv420p|color_range=tv|color_space=bt709",
            ),
        ] {
            let label = format!("{kind:?} {codec:?} {chroma:?} {width}x{height}");
            let Some(encoder) = start_hardware(kind, settings(codec, chroma, 60)) else {
                continue;
            };
            let profile = encoder.profile();
            assert_eq!(
                (profile.kind, profile.codec, profile.chroma),
                (kind, codec, chroma),
                "{label}"
            );
            let size = profile.encoded_size(width as u32, height as u32);
            if size != (width as u32, height as u32) {
                // NVENC keeps 5K in H.265; some VA-API drivers stop at 4K.
                assert_ne!(kind, EncoderKind::Nvenc, "{label} is encoded at {size:?}");
                eprintln!("skipped {label}: {kind:?} encodes it at {size:?}");
                continue;
            }
            let units = exercise(&encoder, width, height);
            drop(encoder);
            let Some(read) = ffmpeg_reads(codec, chroma, &units) else {
                eprintln!("{label}: no ffmpeg to decode with");
                continue;
            };
            assert_eq!(read.probe, expected, "{label}");
            assert_eq!(read.frames, units.len(), "{label}: every frame decodes");
            // Each plane of the keyframe looks like what was captured.
            let mut picture = Picture::default();
            let data = desktop(width, height, 0);
            picture.convert(
                &frame(&data, width as u32, height as u32, PixelLayout::Bgrx),
                chroma,
                profile.fit(),
                &BandPool::new(4),
            );
            let (y, chroma_planes) = read.first.split_at(picture.y.len());
            let (u, v) = chroma_planes.split_at(picture.u.len());
            // A single-frame budget quantizes the keyframe heavily; planes
            // out of place or swapped differ by over 40.
            let planes = [
                ("Y", y, &picture.y),
                ("U", u, &picture.u),
                ("V", v, &picture.v),
            ];
            for (name, decoded, expected) in planes {
                let difference = mean_difference(decoded, expected);
                assert!(difference < 24.0, "{label}: {name} differs by {difference}");
            }
            let swapped = mean_difference(u, &picture.v);
            assert!(swapped > 40.0, "{label}: U is like V ({swapped})");
        }
    }

    /// Submits a DMA-BUF of each layout the GPU offers to `encoder`, which
    /// converts them on the GPU of `node`, and checks each encoded picture
    /// looks like the CPU's conversion of the frame.
    fn encodes_dmabuf_frames(encoder: &VideoEncoder, node: &std::path::Path, label: &str) {
        let (width, height) = (1280_usize, 720_usize);
        let pixels = gpu::tests::desktop(width, height);
        let buffers = {
            let mut gpu = encoder
                .gpu
                .as_ref()
                .expect("the encoder takes DMA-BUF frames")
                .lock()
                .unwrap();
            gpu::tests::buffers_on(node, &mut gpu, width as u32, height as u32, &pixels)
        };
        assert!(!buffers.is_empty(), "{label}: no buffer could be made");
        let mut expected = Picture::default();
        expected.convert(
            &frame(&pixels, width as u32, height as u32, PixelLayout::Bgrx),
            ChromaMode::Yuv420,
            encoder.profile().fit(),
            &BandPool::new(4),
        );
        for buffer in &buffers {
            let modifier = buffer.with_frame(|frame| frame.modifier);
            assert!(
                buffer.with_frame(|frame| encoder.submit_dmabuf(frame)),
                "{label}: modifier {modifier:#x} was refused"
            );
            encoder.request_keyframe();
            let receive = |timeout| {
                RECEIVER.with(|receiver| {
                    let receiver = receiver.borrow();
                    receiver.as_ref().unwrap().recv_timeout(timeout).ok()
                })
            };
            // However long a busy computer takes to encode it.
            let mut units = Vec::new();
            while units
                .last()
                .is_none_or(|unit: &EncodedAccessUnit| !unit.keyframe)
            {
                units.push(receive(Duration::from_secs(30)).unwrap_or_else(|| {
                    panic!(
                        "{label}: no keyframe for modifier {modifier:#x}, {} frames",
                        units.len()
                    )
                }));
            }
            let keyframe = units.len() - 1;
            units.extend(std::iter::from_fn(|| receive(Duration::from_millis(700))));
            let pictures = decode_like_the_linux_viewer(&units[keyframe..]);
            let (size, luma) = pictures.last().expect("the stream decodes");
            assert_eq!(*size, (width, height), "{label}");
            let difference = mean_difference(luma, &expected.y);
            eprintln!(
                "{label}, modifier {modifier:#x}: luma differs by {difference:.2} on average"
            );
            assert!(
                difference < 6.0,
                "{label}, modifier {modifier:#x}: the picture differs by {difference}"
            );
        }
        assert!(encoder.failure().is_none(), "{:?}", encoder.failure());
    }

    #[test]
    fn software_encodes_dmabuf_frames_converted_on_the_gpu() {
        let Some(node) = gpu::gbm::nvidia_render_node() else {
            eprintln!("skipped: no NVIDIA render node to make DMA-BUFs on");
            return;
        };
        let encoder = start(
            settings(Codec::H264, ChromaMode::Yuv420, 30),
            Some(StreamProfile::software(30, 100)),
        )
        .unwrap();
        assert_eq!(encoder.profile().kind, EncoderKind::OpenH264);
        assert!(
            encoder.dmabuf_formats().is_some(),
            "an encoder in software takes DMA-BUF frames on a GPU"
        );
        encodes_dmabuf_frames(&encoder, &node, "OpenH264");
    }

    /// VA-API's zero-copy: DMA-BUF frames converted on the GPU straight
    /// into the session's surfaces, which the first frame checks against
    /// the CPU's conversion. Run on a computer with an Intel or AMD GPU
    /// whose VA-API driver encodes, as a user with access to its render
    /// node:
    /// `cargo test -p meshrmm-agent -- --ignored --nocapture vaapi_encodes_dmabuf_frames`
    #[test]
    #[ignore = "needs an Intel or AMD GPU whose VA-API driver encodes"]
    fn vaapi_encodes_dmabuf_frames_converted_into_its_surfaces() {
        for codec in [Codec::H264, Codec::H265] {
            let Some(encoder) =
                start_hardware(EncoderKind::Vaapi, settings(codec, ChromaMode::Yuv420, 60))
            else {
                panic!("this computer has no VA-API encoder for {codec:?}");
            };
            let node = {
                let gpu = encoder
                    .gpu
                    .as_ref()
                    .expect("the encoder takes DMA-BUF frames")
                    .lock()
                    .unwrap();
                assert!(
                    gpu.converts_into_surfaces(),
                    "{codec:?}: DMA-BUF frames are not converted into VA-API surfaces"
                );
                gpu.surfaces_node().unwrap()
            };
            if codec == Codec::H264 {
                encodes_dmabuf_frames(&encoder, &node, "VA-API H.264");
            } else {
                // The decoder here reads H.264 only: H.265 is checked by
                // the route check, and by encoding without failing.
                let pixels = gpu::tests::desktop(1280, 720);
                let buffers = {
                    let mut gpu = encoder.gpu.as_ref().unwrap().lock().unwrap();
                    gpu::tests::buffers_on(&node, &mut gpu, 1280, 720, &pixels)
                };
                for buffer in &buffers {
                    assert!(buffer.with_frame(|frame| encoder.submit_dmabuf(frame)));
                    RECEIVER.with(|receiver| {
                        receiver
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .expect("an encoded frame")
                    });
                }
                assert!(encoder.failure().is_none(), "{:?}", encoder.failure());
            }
            let gpu = encoder.gpu.as_ref().unwrap().lock().unwrap();
            assert!(
                gpu.device_route_trusted(),
                "{codec:?}: the surface converted into differs from the CPU's conversion, or failed; the log says how"
            );
        }
    }
}
