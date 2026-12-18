//! All displays on Wayland. A Wayland compositor captures one output at a
//! time, so All displays captures each output in a stream of its own and
//! draws their frames into one picture, each where its output sits in the
//! desktop's logical layout. The picture is at the finest scale any output
//! is captured at (pixels per logical unit), scaled down to fit
//! [`LARGEST_PICTURE`], as on macOS.
//!
//! The picture is the desktop's bounding box scaled evenly, so a point of it
//! is the same fraction of the bounding box, which All displays spans in the
//! layout: the viewer's pointer positions map onto the desktop as for any
//! display, and the input backend finds the output under them.
//!
//! The outputs' frames come in memory, never in GPU memory, and are
//! composited on the CPU. A stream of one display keeps its frames on the
//! GPU where the encoder takes them.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::{CursorShape, Display, HeadlessResolution};

use super::{Backend, CaptureSettings, FrameSink, Stream};
use crate::remote::linux::display::{self, ALL_DISPLAYS, Output};
use crate::remote::linux::encoder::{PixelLayout, RawFrame};

/// All displays' picture is scaled to fit this, which every encoder and
/// viewer handles.
const LARGEST_PICTURE: (f64, f64) = (3840.0, 2160.0);
/// How long after the capture starts the picture's layout waits for a frame
/// from every output, which tells the scale it is captured at. An output
/// that sends none by then, such as one asleep, is drawn at the scale the
/// others set.
const LAYOUT_WAIT: Duration = Duration::from_secs(1);
/// How often the compositing thread checks whether it should stop.
const POLL: Duration = Duration::from_millis(100);

/// A Wayland capture backend, which captures one output at a time, with
/// All displays added: its picture composited from a stream of each output.
pub(super) struct AllDisplays(pub(super) Box<dyn Backend>);

impl Backend for AllDisplays {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        Ok(display::with_all_displays(self.0.outputs()?))
    }

    fn start(
        &mut self,
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        if output.name != ALL_DISPLAYS {
            return self.0.start(output, settings, sink);
        }
        let members = self.0.outputs()?;
        match members.len() {
            0 => bail!("the display server reported no displays"),
            1 => self.0.start(&members[0], settings, sink),
            _ => start(self.0.as_mut(), members, settings, sink),
        }
    }

    fn start_each(
        &mut self,
        outputs: &[Output],
        settings: CaptureSettings,
        sinks: Vec<FrameSink>,
    ) -> anyhow::Result<Box<dyn Stream>> {
        self.0.start_each(outputs, settings, sinks)
    }

    fn start_virtual(
        &mut self,
        size: HeadlessResolution,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        self.0.start_virtual(size, settings, sink)
    }
}

/// Several captures as one: it ends when any of them does.
pub(super) struct Streams {
    streams: Vec<Box<dyn Stream>>,
    /// Each capture's pointer shape when last asked, and the shape of the
    /// one that changed last, where the pointer is.
    shapes: Mutex<(Vec<CursorShape>, CursorShape)>,
}

impl Streams {
    pub(super) fn new(streams: Vec<Box<dyn Stream>>) -> Self {
        let shapes = vec![CursorShape::Default; streams.len()];
        Self {
            streams,
            shapes: Mutex::new((shapes, CursorShape::Default)),
        }
    }
}

impl Stream for Streams {
    fn poll_ended(&mut self) -> Option<anyhow::Error> {
        self.streams
            .iter_mut()
            .find_map(|stream| stream.poll_ended())
    }

    /// A capture that has to start again for the change starts them all
    /// again, so the rest need not be told.
    fn set_cursor_capture(&mut self, enabled: bool) -> bool {
        self.streams
            .iter_mut()
            .all(|stream| stream.set_cursor_capture(enabled))
    }

    fn cursor_shape(&self) -> CursorShape {
        let mut shapes = self.shapes.lock().unwrap_or_else(|e| e.into_inner());
        let (last, current) = &mut *shapes;
        for (stream, last) in self.streams.iter().zip(last.iter_mut()) {
            let shape = stream.cursor_shape();
            if shape != *last {
                *last = shape;
                *current = shape;
            }
        }
        *current
    }
}

/// Where each output sits in All displays' picture.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layout {
    width: usize,
    height: usize,
    /// Each output's left, top, width and height in the picture, in pixels.
    rects: Vec<Rect>,
}

type Rect = (usize, usize, usize, usize);

/// Lays out `members` in one picture at the finest of their `scales`
/// (pixels per logical unit), and at least their logical size, scaled down
/// to fit [`LARGEST_PICTURE`]. Every edge is even, as 4:2:0 needs.
fn layout(members: &[Output], scales: &[f64]) -> Option<Layout> {
    let displays: Vec<Display> = members.iter().map(Output::display).collect();
    let (left, top, all_width, all_height) = display::bounds(&displays)?;
    let finest = scales
        .iter()
        .copied()
        .filter(|scale| scale.is_finite())
        .fold(1.0_f64, f64::max);
    let scale = finest
        .min(LARGEST_PICTURE.0 / f64::from(all_width))
        .min(LARGEST_PICTURE.1 / f64::from(all_height));
    let even = |value: f64| (value.round() as usize) & !1;
    // A size is at least one 4:2:0 block.
    let size = |value: f64| even(value).max(2);
    let (width, height) = (
        size(f64::from(all_width) * scale),
        size(f64::from(all_height) * scale),
    );
    let rects = members
        .iter()
        .map(|member| {
            let left = even(f64::from(member.x - left) * scale).min(width - 2);
            let top = even(f64::from(member.y - top) * scale).min(height - 2);
            (
                left,
                top,
                size(f64::from(member.width) * scale).min(width - left),
                size(f64::from(member.height) * scale).min(height - top),
            )
        })
        .collect();
    Some(Layout {
        width,
        height,
        rects,
    })
}

/// An output's latest frame, copied out of its capture with rows packed.
#[derive(Debug, Clone)]
struct Picture {
    data: Vec<u8>,
    width: usize,
    height: usize,
    layout: PixelLayout,
    timestamp_us: u64,
}

impl Picture {
    fn empty() -> Self {
        Self {
            data: Vec::new(),
            width: 0,
            height: 0,
            layout: PixelLayout::Bgrx,
            timestamp_us: 0,
        }
    }

    /// Copies `frame` in, reusing this picture's memory.
    fn copy(&mut self, frame: &RawFrame<'_>) {
        let (width, height) = (frame.width as usize, frame.height as usize);
        self.data.clear();
        for row in frame.data.chunks(frame.stride).take(height) {
            self.data.extend_from_slice(&row[..width * 4]);
        }
        self.width = width;
        self.height = height;
        self.layout = frame.layout;
        self.timestamp_us = frame.timestamp_us;
    }
}

/// Byte offsets of red, green and blue in a pixel of `layout`.
fn offsets(layout: PixelLayout) -> (usize, usize, usize) {
    match layout {
        PixelLayout::Bgrx => (2, 1, 0),
        PixelLayout::Rgbx => (0, 1, 2),
        PixelLayout::Xrgb => (1, 2, 3),
        PixelLayout::Xbgr => (3, 2, 1),
    }
}

/// Draws `picture` into `rect` of `canvas`, BGRx pixels `stride` bytes a
/// row: pixel for pixel when the sizes match, otherwise each canvas pixel
/// the average of the picture's pixels under it.
fn draw(canvas: &mut [u8], stride: usize, (left, top, width, height): Rect, picture: &Picture) {
    if picture.width == 0 || picture.height == 0 || width == 0 || height == 0 {
        return;
    }
    let (red, green, blue) = offsets(picture.layout);
    let source_stride = picture.width * 4;
    let target = |row: usize| {
        let start = (top + row) * stride + left * 4;
        start..start + width * 4
    };
    if (picture.width, picture.height) == (width, height) {
        for (row, source) in picture.data.chunks_exact(source_stride).enumerate() {
            let line = &mut canvas[target(row)];
            if picture.layout == PixelLayout::Bgrx {
                line.copy_from_slice(source);
            } else {
                for (pixel, from) in line.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
                    pixel.copy_from_slice(&[from[blue], from[green], from[red], 255]);
                }
            }
        }
        return;
    }
    // The span of source pixels under each target pixel: at least one,
    // which upscales by repeating pixels.
    let spans = |source: usize, target: usize| -> Vec<(usize, usize)> {
        (0..target)
            .map(|index| {
                let start = (index * source / target).min(source - 1);
                let end = ((index + 1) * source / target).clamp(start + 1, source);
                (start, end)
            })
            .collect()
    };
    let columns = spans(picture.width, width);
    for (row, &(first, last)) in spans(picture.height, height).iter().enumerate() {
        let line = &mut canvas[target(row)];
        for (pixel, &(start, end)) in line.chunks_exact_mut(4).zip(&columns) {
            let mut sums = [0_u32; 3];
            for source_row in first..last {
                let source = &picture.data[source_row * source_stride..][start * 4..end * 4];
                for from in source.chunks_exact(4) {
                    sums[0] += u32::from(from[blue]);
                    sums[1] += u32::from(from[green]);
                    sums[2] += u32::from(from[red]);
                }
            }
            let count = ((last - first) * (end - start)) as u32;
            pixel.copy_from_slice(&[
                (sums[0] / count) as u8,
                (sums[1] / count) as u8,
                (sums[2] / count) as u8,
                255,
            ]);
        }
    }
}

/// An output's place in the composite.
struct Slot {
    picture: Picture,
    /// Whether a frame has come.
    seen: bool,
    /// Whether a frame came since the picture was last drawn.
    fresh: bool,
}

struct State {
    slots: Vec<Slot>,
    /// Whether any output sent a frame since the last composite.
    dirty: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    stopped: AtomicBool,
    ended: Mutex<Option<String>>,
}

impl Shared {
    /// Keeps output `index`'s frame for the next composite.
    fn store(&self, index: usize, frame: &RawFrame<'_>) {
        if !frame.encodable() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut state.slots[index];
        slot.picture.copy(frame);
        slot.seen = true;
        slot.fresh = true;
        state.dirty = true;
        drop(state);
        self.changed.notify_one();
    }
}

/// Captures each of `members` and sends their composite to `sink`.
fn start(
    backend: &mut dyn Backend,
    members: Vec<Output>,
    settings: CaptureSettings,
    sink: FrameSink,
) -> anyhow::Result<Box<dyn Stream>> {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            slots: members
                .iter()
                .map(|_| Slot {
                    picture: Picture::empty(),
                    seen: false,
                    fresh: false,
                })
                .collect(),
            dirty: false,
        }),
        changed: Condvar::new(),
        stopped: AtomicBool::new(false),
        ended: Mutex::new(None),
    });
    let sinks = (0..members.len())
        .map(|index| {
            let shared = Arc::clone(&shared);
            Arc::new(move |frame: &RawFrame<'_>| shared.store(index, frame)) as FrameSink
        })
        .collect();
    let frames_per_second = settings.frames_per_second;
    let streams = backend.start_each(
        &members,
        CaptureSettings {
            gpu: None,
            ..settings
        },
        sinks,
    )?;
    tracing::info!(
        outputs = ?members.iter().map(|member| member.name.as_str()).collect::<Vec<_>>(),
        "capturing All displays from each output"
    );
    let worker = Arc::clone(&shared);
    let thread = std::thread::Builder::new()
        .name("meshrmm-composite".into())
        .spawn(move || {
            if let Err(error) = composite(&worker, &members, frames_per_second, &sink) {
                *worker.ended.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("{error:#}"));
            }
        })
        .context("could not start compositing All displays")?;
    Ok(Box::new(Composite {
        streams: Some(streams),
        shared,
        thread: Some(thread),
    }))
}

/// Draws the outputs' frames into one picture as they come, at most
/// `frames_per_second` times a second, and sends it to `sink`, until
/// stopped.
fn composite(
    shared: &Shared,
    members: &[Output],
    frames_per_second: u32,
    sink: &FrameSink,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let interval = Duration::from_secs(1) / frames_per_second.max(1);
    let mut next = started;
    let mut canvas: Option<(Layout, Vec<u8>)> = None;
    loop {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if shared.stopped.load(Ordering::SeqCst) {
                return Ok(());
            }
            let now = Instant::now();
            let laid_out = canvas.is_some()
                || state.slots.iter().all(|slot| slot.seen)
                || now >= started + LAYOUT_WAIT;
            if state.dirty && now >= next && laid_out {
                break;
            }
            let wait = if !state.dirty {
                POLL
            } else if now < next {
                next - now
            } else {
                (started + LAYOUT_WAIT).saturating_duration_since(now)
            };
            state = shared
                .changed
                .wait_timeout(state, wait.min(POLL))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let (layout, pixels) = match &mut canvas {
            Some(canvas) => canvas,
            None => {
                let scales: Vec<f64> = state
                    .slots
                    .iter()
                    .zip(members)
                    .filter(|(slot, _)| slot.seen)
                    .map(|(slot, member)| slot.picture.width as f64 / f64::from(member.width))
                    .collect();
                let layout = layout(members, &scales).context("the displays cover no area")?;
                tracing::info!(
                    width = layout.width,
                    height = layout.height,
                    rects = ?layout.rects,
                    "laid out All displays"
                );
                let pixels = vec![0; layout.width * layout.height * 4];
                canvas.insert((layout, pixels))
            }
        };
        let stride = layout.width * 4;
        let mut timestamp_us = 0;
        for (slot, &rect) in state.slots.iter_mut().zip(&layout.rects) {
            if slot.fresh {
                draw(pixels, stride, rect, &slot.picture);
                slot.fresh = false;
                timestamp_us = timestamp_us.max(slot.picture.timestamp_us);
            }
        }
        state.dirty = false;
        drop(state);
        sink(&RawFrame {
            data: pixels,
            width: layout.width as u32,
            height: layout.height as u32,
            stride,
            layout: PixelLayout::Bgrx,
            timestamp_us,
        });
        next = Instant::now() + interval;
    }
}

/// All displays' capture: a capture of each output, and the thread that
/// composites them.
struct Composite {
    streams: Option<Box<dyn Stream>>,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Stream for Composite {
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
        self.streams.as_mut()?.poll_ended()
    }

    fn set_cursor_capture(&mut self, enabled: bool) -> bool {
        self.streams
            .as_mut()
            .is_some_and(|streams| streams.set_cursor_capture(enabled))
    }

    fn cursor_shape(&self) -> CursorShape {
        self.streams
            .as_ref()
            .map_or(CursorShape::Default, |streams| streams.cursor_shape())
    }
}

impl Drop for Composite {
    fn drop(&mut self) {
        // The captures stop first, so no frame comes after the thread ends.
        self.streams.take();
        self.shared.stopped.store(true, Ordering::SeqCst);
        drop(self.shared.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: i32, y: i32, width: u32, height: u32) -> Output {
        Output {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            primary: x == 0 && y == 0,
        }
    }

    #[test]
    fn outputs_are_laid_out_where_they_sit_in_the_desktop() {
        let members = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 1920, 0, 1280, 1024),
        ];
        let laid = layout(&members, &[1.0, 1.0]).unwrap();
        assert_eq!((laid.width, laid.height), (3200, 1080));
        assert_eq!(laid.rects, [(0, 0, 1920, 1080), (1920, 0, 1280, 1024)]);
        // Left of and above the origin.
        let members = [
            output("A", -1280, -200, 1280, 1024),
            output("B", 0, 0, 1920, 1080),
        ];
        let laid = layout(&members, &[]).unwrap();
        assert_eq!((laid.width, laid.height), (3200, 1280));
        assert_eq!(laid.rects, [(0, 0, 1280, 1024), (1280, 200, 1920, 1080)]);
    }

    #[test]
    fn the_layout_takes_the_finest_scale_and_fits_the_largest_picture() {
        // A 2x laptop panel beside a 1x monitor: the picture is at 2x.
        let members = [
            output("eDP-1", 0, 0, 1440, 900),
            output("DP-1", 1440, 0, 1920, 1080),
        ];
        let laid = layout(&members, &[2.0, 1.0]).unwrap();
        // 3360x1080 at 2x is 6720x2160, scaled down to 3840 wide.
        assert_eq!((laid.width, laid.height), (3840, 1234));
        assert_eq!(laid.rects[0], (0, 0, 1646, 1028));
        assert_eq!(laid.rects[1], (1646, 0, 2194, 1234));
        // Three 4K monitors in a row fit the largest picture.
        let members = [
            output("DP-1", 0, 0, 3840, 2160),
            output("DP-2", 3840, 0, 3840, 2160),
            output("DP-3", 7680, 0, 3840, 2160),
        ];
        let laid = layout(&members, &[1.0; 3]).unwrap();
        assert_eq!((laid.width, laid.height), (3840, 720));
        assert_eq!(
            laid.rects,
            [
                (0, 0, 1280, 720),
                (1280, 0, 1280, 720),
                (2560, 0, 1280, 720)
            ]
        );
        assert!(layout(&[], &[]).is_none());
    }

    fn picture(width: usize, height: usize, layout: PixelLayout, pixel: [u8; 4]) -> Picture {
        Picture {
            data: pixel.repeat(width * height),
            width,
            height,
            layout,
            timestamp_us: 0,
        }
    }

    /// The blue, green and red of the BGRx pixel at `(x, y)`.
    fn pixel(canvas: &[u8], stride: usize, x: usize, y: usize) -> [u8; 3] {
        canvas[y * stride + x * 4..][..3].try_into().unwrap()
    }

    #[test]
    fn frames_are_drawn_into_their_place_as_bgrx() {
        let (width, height) = (8, 4);
        let stride = width * 4;
        let mut canvas = vec![0; stride * height];
        // Red in RGBx, at full size, on the left.
        draw(
            &mut canvas,
            stride,
            (0, 0, 4, 4),
            &picture(4, 4, PixelLayout::Rgbx, [255, 0, 0, 0]),
        );
        // Blue in BGRx at twice the size, scaled down on the right.
        draw(
            &mut canvas,
            stride,
            (4, 0, 4, 2),
            &picture(8, 4, PixelLayout::Bgrx, [255, 0, 0, 0]),
        );
        assert_eq!(pixel(&canvas, stride, 0, 0), [0, 0, 255]);
        assert_eq!(pixel(&canvas, stride, 3, 3), [0, 0, 255]);
        assert_eq!(pixel(&canvas, stride, 4, 0), [255, 0, 0]);
        assert_eq!(pixel(&canvas, stride, 7, 1), [255, 0, 0]);
        // Below the smaller output stays black.
        assert_eq!(pixel(&canvas, stride, 5, 2), [0, 0, 0]);
    }

    #[test]
    fn scaling_down_averages_and_scaling_up_repeats() {
        let stride = 2 * 4;
        let mut canvas = vec![0; stride * 2];
        // Half white, half black in XRGB: each half becomes one pixel.
        let mut half = picture(4, 2, PixelLayout::Xrgb, [0, 0, 0, 0]);
        for row in half.data.chunks_exact_mut(16) {
            row[..8].fill(255);
        }
        draw(&mut canvas, stride, (0, 0, 2, 2), &half);
        assert_eq!(pixel(&canvas, stride, 0, 1), [255, 255, 255]);
        assert_eq!(pixel(&canvas, stride, 1, 1), [0, 0, 0]);
        // One grey pixel fills a larger place.
        let mut canvas = vec![0; stride * 2];
        draw(
            &mut canvas,
            stride,
            (0, 0, 2, 2),
            &picture(1, 1, PixelLayout::Xbgr, [0, 10, 20, 30]),
        );
        assert!(
            canvas
                .chunks_exact(4)
                .all(|pixel| pixel == [10, 20, 30, 255].as_slice())
        );
    }

    #[test]
    fn copies_pack_the_frames_rows() {
        let data: Vec<u8> = (0..24).collect();
        let mut picture = Picture::empty();
        picture.copy(&RawFrame {
            data: &data,
            width: 2,
            height: 2,
            stride: 12,
            layout: PixelLayout::Xrgb,
            timestamp_us: 7,
        });
        assert_eq!(
            picture.data,
            [0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19]
        );
        assert_eq!((picture.width, picture.height), (2, 2));
        assert_eq!(picture.layout, PixelLayout::Xrgb);
    }

    /// A capture backend whose outputs send solid frames of a size and
    /// colour of their own.
    struct Solid {
        outputs: Vec<Output>,
        frames: Vec<((usize, usize), [u8; 4])>,
    }

    struct Sending {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        shape: CursorShape,
    }

    impl Stream for Sending {
        fn poll_ended(&mut self) -> Option<anyhow::Error> {
            None
        }

        fn set_cursor_capture(&mut self, _enabled: bool) -> bool {
            true
        }

        fn cursor_shape(&self) -> CursorShape {
            self.shape
        }
    }

    impl Drop for Sending {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Backend for Solid {
        fn name(&self) -> &'static str {
            "solid"
        }

        fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
            Ok(self.outputs.clone())
        }

        fn start(
            &mut self,
            output: &Output,
            settings: CaptureSettings,
            sink: FrameSink,
        ) -> anyhow::Result<Box<dyn Stream>> {
            assert!(
                settings.gpu.is_none(),
                "All displays takes frames in memory"
            );
            let index = self
                .outputs
                .iter()
                .position(|candidate| candidate == output)
                .unwrap();
            let ((width, height), colour) = self.frames[index];
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                let data = colour.repeat(width * height);
                while !stopped.load(Ordering::SeqCst) {
                    sink(&RawFrame {
                        data: &data,
                        width: width as u32,
                        height: height as u32,
                        stride: width * 4,
                        layout: PixelLayout::Bgrx,
                        timestamp_us: 1,
                    });
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            Ok(Box::new(Sending {
                stop,
                thread: Some(thread),
                shape: CursorShape::Default,
            }))
        }
    }

    #[test]
    fn all_displays_composites_a_capture_of_each_output() {
        let outputs = vec![output("A", 0, 0, 64, 32), output("B", 64, 16, 32, 16)];
        let mut backend = AllDisplays(Box::new(Solid {
            outputs: outputs.clone(),
            // B is captured at twice its logical size.
            frames: vec![((64, 32), [255, 0, 0, 0]), ((64, 32), [0, 0, 255, 0])],
        }));
        let listed = backend.outputs().unwrap();
        assert_eq!(listed.len(), 3);
        let all = &listed[2];
        assert_eq!(all.name, ALL_DISPLAYS);
        let frames = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&frames);
        let mut stream = backend
            .start(
                all,
                CaptureSettings {
                    frames_per_second: 60,
                    capture_cursor: true,
                    gpu: None,
                },
                Arc::new(move |frame: &RawFrame<'_>| {
                    seen.lock().unwrap().push((
                        frame.width,
                        frame.height,
                        frame.data[..frame.stride * frame.height as usize].to_vec(),
                    ));
                }),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (width, height, data) = loop {
            assert!(stream.poll_ended().is_none());
            assert!(Instant::now() < deadline, "no composite arrived");
            if let Some(frame) = frames.lock().unwrap().last().cloned() {
                break frame;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(stream);
        // At B's scale, 2x: 96x32 logical is 192x64.
        assert_eq!((width, height), (192, 64));
        let stride = 192 * 4;
        assert_eq!(pixel(&data, stride, 0, 0), [255, 0, 0]);
        assert_eq!(pixel(&data, stride, 127, 63), [255, 0, 0]);
        assert_eq!(pixel(&data, stride, 128, 32), [0, 0, 255]);
        assert_eq!(pixel(&data, stride, 191, 63), [0, 0, 255]);
        // Above B, outside every output, is black.
        assert_eq!(pixel(&data, stride, 150, 10), [0, 0, 0]);
        // Any one display is captured alone.
        let mut stream = backend
            .start(
                &outputs[1],
                CaptureSettings {
                    frames_per_second: 60,
                    capture_cursor: true,
                    gpu: None,
                },
                Arc::new(|_: &RawFrame<'_>| {}),
            )
            .unwrap();
        assert!(stream.poll_ended().is_none());
    }

    #[test]
    fn the_pointer_shape_is_the_one_that_changed_last() {
        let sending = |shape| -> Box<dyn Stream> {
            Box::new(Sending {
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
                shape,
            })
        };
        let mut streams = Streams::new(vec![
            sending(CursorShape::Default),
            sending(CursorShape::Text),
        ]);
        assert_eq!(streams.cursor_shape(), CursorShape::Text);
        streams.streams[0] = sending(CursorShape::Pointer);
        assert_eq!(streams.cursor_shape(), CursorShape::Pointer);
        // The one that did not change since does not take over.
        assert_eq!(streams.cursor_shape(), CursorShape::Pointer);
        assert!(streams.set_cursor_capture(false));
        assert!(streams.poll_ended().is_none());
    }

    /// The latest frame a capture sent: its size and packed BGRx pixels.
    type Latest = Arc<Mutex<Option<(usize, usize, Vec<u8>)>>>;

    fn keep_latest() -> (Latest, FrameSink) {
        let latest: Latest = Arc::default();
        let kept = Arc::clone(&latest);
        let sink: FrameSink = Arc::new(move |frame: &RawFrame<'_>| {
            let mut picture = Picture::empty();
            picture.copy(frame);
            let (width, height) = (picture.width, picture.height);
            let mut bgrx = vec![0; width * height * 4];
            draw(&mut bgrx, width * 4, (0, 0, width, height), &picture);
            *kept.lock().unwrap() = Some((width, height, bgrx));
        });
        (latest, sink)
    }

    /// Waits for a frame newer than the one `latest` holds now.
    fn next_frame(latest: &Latest, stream: &mut Box<dyn Stream>) -> (usize, usize, Vec<u8>) {
        newer_frame(latest, stream, Duration::from_secs(10)).expect("no frame arrived")
    }

    /// A frame newer than the one `latest` holds now, if one comes within
    /// `timeout`: the screen may not change.
    fn newer_frame(
        latest: &Latest,
        stream: &mut Box<dyn Stream>,
        timeout: Duration,
    ) -> Option<(usize, usize, Vec<u8>)> {
        latest.lock().unwrap().take();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(error) = stream.poll_ended() {
                panic!("the capture ended: {error:#}");
            }
            if let Some(frame) = latest.lock().unwrap().clone() {
                return Some(frame);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The picture once `region` of it stops changing.
    fn settled(
        latest: &Latest,
        stream: &mut Box<dyn Stream>,
        region: Rect,
    ) -> (usize, usize, Vec<u8>) {
        let mut last = latest
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| next_frame(latest, stream));
        let deadline = Instant::now() + Duration::from_secs(20);
        while let Some(frame) = newer_frame(latest, stream, Duration::from_secs(1)) {
            assert!(Instant::now() < deadline, "the screen did not settle");
            let still = changed(&last, &frame, region).is_none();
            last = frame;
            if still {
                break;
            }
        }
        last
    }

    /// The mean difference per channel between `rect` of the composite and
    /// `reference`, an output's own frame, scaled to the rect.
    fn difference(composite: &(usize, usize, Vec<u8>), rect: Rect, reference: &Picture) -> f64 {
        let (_, _, width, height) = rect;
        let mut scaled = vec![0; width * height * 4];
        draw(&mut scaled, width * 4, (0, 0, width, height), reference);
        let stride = composite.0 * 4;
        let mut total = 0_u64;
        for row in 0..height {
            let line = &composite.2[(rect.1 + row) * stride + rect.0 * 4..][..width * 4];
            let expected = &scaled[row * width * 4..][..width * 4];
            for (pixel, expected) in line.chunks_exact(4).zip(expected.chunks_exact(4)) {
                for channel in 0..3 {
                    total += u64::from(pixel[channel].abs_diff(expected[channel]));
                }
            }
        }
        total as f64 / (width * height * 3) as f64
    }

    /// The bounding box of the pixels that differ between two frames
    /// within `rect`: left, top, right and bottom, inclusive.
    fn changed(
        before: &(usize, usize, Vec<u8>),
        after: &(usize, usize, Vec<u8>),
        rect: Rect,
    ) -> Option<(usize, usize, usize, usize)> {
        let stride = before.0 * 4;
        let mut found: Option<(usize, usize, usize, usize)> = None;
        for y in rect.1..rect.1 + rect.3 {
            for x in rect.0..rect.0 + rect.2 {
                let at = y * stride + x * 4;
                if before.2[at..at + 3] != after.2[at..at + 3] {
                    found = Some(match found {
                        None => (x, y, x, y),
                        Some((left, top, right, bottom)) => {
                            (left.min(x), top.min(y), right.max(x), bottom.max(y))
                        }
                    });
                }
            }
        }
        found
    }

    /// Run inside a GNOME Wayland session with two monitors, such as
    /// `gnome-shell --headless --virtual-monitor 1920x1080 --virtual-monitor
    /// 1280x1024`, with `WAYLAND_DISPLAY` and `DBUS_SESSION_BUS_ADDRESS`
    /// naming it, once the desktop has finished drawing after it starts.
    /// Streams All displays, checks each output's place in the
    /// picture shows that output's own capture, and moves the pointer
    /// through Mutter's remote desktop session onto each output, checking
    /// it is drawn where the viewer pointed.
    #[test]
    #[ignore = "captures the session in WAYLAND_DISPLAY and moves its pointer"]
    fn streams_all_displays_and_points_on_each() {
        use meshrmm_protocol::{DesktopSession, RemoteInput};

        use crate::remote::linux::input::InputController;

        // A session offered as one of its own takes input through Mutter's
        // remote desktop session, as a headless GNOME session does.
        display::offer_under(DesktopSession::Graphical {
            id: "test".into(),
            user: "test".into(),
            kind: "GNOME headless".into(),
        });
        let mut backend = super::super::detect().unwrap();
        let outputs = backend.outputs().unwrap();
        eprintln!("{}: {outputs:?}", backend.name());
        let all = outputs
            .iter()
            .find(|output| output.name == ALL_DISPLAYS)
            .expect("several monitors offer All displays")
            .clone();
        let members: Vec<Output> = outputs
            .iter()
            .filter(|output| output.name != ALL_DISPLAYS)
            .cloned()
            .collect();
        let settings = CaptureSettings {
            frames_per_second: 30,
            capture_cursor: true,
            gpu: None,
        };
        // Each output's own capture, to compare with.
        let references: Vec<Picture> = members
            .iter()
            .map(|member| {
                let (latest, sink) = keep_latest();
                let mut stream = backend.start(member, settings.clone(), sink).unwrap();
                let (width, height, data) = next_frame(&latest, &mut stream);
                eprintln!("{} alone: {width}x{height}", member.name);
                Picture {
                    data,
                    width,
                    height,
                    layout: PixelLayout::Bgrx,
                    timestamp_us: 0,
                }
            })
            .collect();
        let (latest, sink) = keep_latest();
        let mut stream = backend.start(&all, settings, sink).unwrap();
        let first = next_frame(&latest, &mut stream);
        let scales: Vec<f64> = references
            .iter()
            .zip(&members)
            .map(|(reference, member)| reference.width as f64 / f64::from(member.width))
            .collect();
        let laid = layout(&members, &scales).unwrap();
        eprintln!("All displays: {}x{}, {:?}", first.0, first.1, laid.rects);
        assert_eq!((first.0, first.1), (laid.width, laid.height));
        for ((member, reference), &rect) in members.iter().zip(&references).zip(&laid.rects) {
            let own = difference(&first, rect, reference);
            eprintln!("{} differs from its own capture by {own:.2}", member.name);
            assert!(own < 4.0, "{} is in its place", member.name);
        }
        // The viewer points at the middle of each output in turn.
        let displays: Vec<Display> = outputs.iter().map(Output::display).collect();
        let active = all.display();
        let mut input = InputController::through(Box::new(super::super::MutterInput));
        input.set_active_display(active.clone(), displays).unwrap();
        let fraction = |point: i32, start: i32, size: u32| {
            ((f64::from(point - start) / f64::from(size - 1)) * f64::from(u16::MAX)).round() as u16
        };
        // GNOME's top bar, on the primary monitor, is shorter than this.
        const TOP_BAR: usize = 48;
        let mut point_at = |(x, y): (i32, i32)| {
            input
                .apply(RemoteInput::PointerMove {
                    display_id: active.id,
                    x: fraction(x, active.x, active.width),
                    y: fraction(y, active.y, active.height),
                })
                .unwrap();
        };
        let middle = |output: &Output| {
            (
                output.x + output.width as i32 / 2,
                output.y + output.height as i32 / 2,
            )
        };
        for (index, (member, &rect)) in members.iter().zip(&laid.rects).enumerate() {
            // Below the top bar, whose clock ticks.
            let below_bar = (rect.0, rect.1 + TOP_BAR, rect.2, rect.3 - TOP_BAR);
            // Off this output first, onto the middle of the next one.
            point_at(middle(&members[(index + 1) % members.len()]));
            let before = settled(&latest, &mut stream, below_bar);
            let target = middle(member);
            point_at(target);
            // Where the viewer pointed, in the picture.
            let expected = (rect.0 + rect.2 / 2, rect.1 + rect.3 / 2);
            let deadline = Instant::now() + Duration::from_secs(10);
            let drawn = loop {
                assert!(
                    Instant::now() < deadline,
                    "the pointer appeared on {}",
                    member.name
                );
                let frame = next_frame(&latest, &mut stream);
                // A change the size of a pointer.
                if let Some(drawn) = changed(&before, &frame, below_bar)
                    && drawn.2 - drawn.0 < 64
                    && drawn.3 - drawn.1 < 64
                {
                    break drawn;
                }
            };
            eprintln!(
                "pointed at {target:?} on {}: drawn at {drawn:?}, expected from {expected:?}",
                member.name
            );
            assert!(
                drawn.0.abs_diff(expected.0) <= 8 && drawn.1.abs_diff(expected.1) <= 8,
                "the pointer is drawn where the viewer pointed on {}",
                member.name
            );
        }
        drop(stream);
    }
}
