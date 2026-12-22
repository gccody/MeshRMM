//! A JPEG of the main display for the dashboard's thumbnail or a request for
//! help, from one frame of a short capture.
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::Context;

use super::capture::{self, CaptureSettings};
use super::encoder::{PixelLayout, RawFrame};
use crate::remote::support::client::Screenshot;
use crate::remote::thumbnail::{
    Capture, Layout, MAX_HEIGHT, MAX_WIDTH, Pixels, Signature, encode_if_changed,
};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const QUALITY: u8 = 70;

/// A picture as RGB: its width, height and pixels.
type Rgb = (u16, u16, Vec<u8>);

/// The main display, scaled to fit the thumbnail box, as a JPEG unless it
/// looks like `previous`.
pub(crate) fn main_display(previous: Option<&Signature>) -> anyhow::Result<Capture> {
    let image = grab((MAX_WIDTH, MAX_HEIGHT))?;
    let (columns, rows) = (usize::from(image.0), usize::from(image.1));
    let pixels = Pixels::new(&image.2, columns, rows, columns * 3, Layout::RGB)?;
    encode_if_changed(Signature::of(&pixels), previous, || encode(&image))
}

/// The main display, scaled to fit `size`, for a request for help.
pub(crate) fn screenshot(size: (u32, u32)) -> anyhow::Result<Screenshot> {
    let image = grab(size)?;
    Ok(Screenshot {
        jpeg: encode(&image)?,
        width: image.0.into(),
        height: image.1.into(),
        pixels: image.2,
    })
}

fn encode((width, height, rgb): &Rgb) -> anyhow::Result<Vec<u8>> {
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, QUALITY)
        .encode(rgb, *width, *height, jpeg_encoder::ColorType::Rgb)
        .context("could not encode the picture of the screen")?;
    Ok(jpeg)
}

/// One frame of the main display, scaled to fit `size`.
fn grab(size: (u32, u32)) -> anyhow::Result<Rgb> {
    let mut backend = capture::detect()?;
    let outputs = backend.outputs()?;
    let output = super::display::choose(&outputs, None)?;
    let (sender, frames) = mpsc::sync_channel(1);
    let sender = Mutex::new(Some(sender));
    let stream = backend.start(
        &output,
        CaptureSettings {
            frames_per_second: 10,
            capture_cursor: false,
            gpu: None,
        },
        Arc::new(move |frame: &RawFrame<'_>| {
            if let Some(sender) = sender.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = sender.send(scale(frame, size));
            }
        }),
    )?;
    let image = frames
        .recv_timeout(FIRST_FRAME_TIMEOUT)
        .context("the display server sent no frame for the picture")?;
    drop(stream);
    Ok(image)
}

/// The frame fitted in `size`, as RGB, by averaging the source pixels under
/// each of the picture's.
fn scale(frame: &RawFrame<'_>, size: (u32, u32)) -> Rgb {
    let (width, height) = crate::remote::thumbnail::fitted((frame.width, frame.height), size);
    let (red, green, blue) = match frame.layout {
        PixelLayout::Bgrx => (2, 1, 0),
        PixelLayout::Rgbx => (0, 1, 2),
        PixelLayout::Xrgb => (1, 2, 3),
        PixelLayout::Xbgr => (3, 2, 1),
    };
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height {
        let top = y * frame.height / height;
        let bottom = ((y + 1) * frame.height / height).max(top + 1);
        for x in 0..width {
            let left = x * frame.width / width;
            let right = ((x + 1) * frame.width / width).max(left + 1);
            let mut sums = [0_u32; 3];
            for row in top..bottom {
                let line = &frame.data[row as usize * frame.stride..];
                for column in left..right {
                    let pixel = &line[column as usize * 4..column as usize * 4 + 4];
                    sums[0] += u32::from(pixel[red]);
                    sums[1] += u32::from(pixel[green]);
                    sums[2] += u32::from(pixel[blue]);
                }
            }
            let count = (bottom - top) * (right - left);
            rgb.extend(sums.iter().map(|sum| (sum / count) as u8));
        }
    }
    (width as u16, height as u16, rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run in a desktop session; saves the thumbnail as
    /// /tmp/meshrmm-snapshot.jpg to look at.
    #[test]
    #[ignore = "captures the session's screen"]
    fn captures_the_main_display() {
        let Capture::Changed { jpeg, .. } = main_display(None).unwrap() else {
            panic!("a capture without an image to compare with was not encoded");
        };
        assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
        std::fs::write("/tmp/meshrmm-snapshot.jpg", jpeg).unwrap();
    }

    /// Run in a desktop session: streams the main display through the
    /// encoder for a few seconds.
    #[test]
    #[ignore = "captures the session's screen"]
    fn streams_the_main_display() {
        use crate::remote::linux::encoder::{EncoderSettings, VideoEncoder};

        let mut backend = capture::detect().unwrap();
        let outputs = backend.outputs().unwrap();
        eprintln!("{}: {outputs:?}", backend.name());
        let output = super::super::display::choose(&outputs, None).unwrap();
        let (sender, units) = mpsc::channel();
        let encoder = Arc::new(
            VideoEncoder::start(
                EncoderSettings {
                    frames_per_second: 30,
                    bitrate_bits_per_second: 4_000_000,
                    scale_percent: 100,
                    codec: meshrmm_protocol::Codec::H264,
                    chroma: meshrmm_protocol::ChromaMode::Yuv420,
                },
                Arc::new(move |unit| {
                    let _ = sender.send(unit);
                }),
            )
            .unwrap(),
        );
        let frames = Arc::clone(&encoder);
        let mut stream = backend
            .start(
                &output,
                CaptureSettings {
                    frames_per_second: 30,
                    capture_cursor: true,
                    gpu: None,
                },
                Arc::new(move |frame: &RawFrame<'_>| frames.submit(frame)),
            )
            .unwrap();
        let first = units.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(first.keyframe);
        encoder.request_keyframe();
        let seconds = std::env::var("MESHRMM_STREAM_SECONDS")
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or(3);
        let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
        let (mut count, mut keyframes) = (1, 1);
        while let Ok(unit) =
            units.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        {
            count += 1;
            keyframes += usize::from(unit.keyframe);
        }
        eprintln!("{count} frames, {keyframes} keyframes");
        assert!(keyframes >= 2, "a requested keyframe arrives");
        assert!(stream.poll_ended().is_none());
    }

    /// Run in a GNOME or KDE session on a computer with an NVIDIA GPU:
    /// streams the main display through NVENC with frames in GPU memory,
    /// and checks they came as DMA-BUFs and decode to the screen.
    #[test]
    #[ignore = "captures the session's screen"]
    fn streams_the_main_display_from_gpu_memory() {
        let (on_gpu, in_memory) = stream_through_the_gpu(true, false);
        assert!(on_gpu > 0, "frames came in GPU memory");
        assert_eq!(in_memory, 0, "no frame came through memory");
    }

    /// As above, with every GPU frame refused: the screencast is
    /// renegotiated to frames in memory and goes on.
    #[test]
    #[ignore = "captures the session's screen"]
    fn falls_back_to_frames_in_memory_when_gpu_frames_fail() {
        let (on_gpu, in_memory) = stream_through_the_gpu(false, false);
        assert_eq!(on_gpu, 1, "the first refused frame renegotiates");
        assert!(in_memory > 0, "frames came through memory after it");
    }

    /// As the first, encoding in software (OpenH264), as on a computer
    /// without NVENC or VA-API: the frames stay DMA-BUFs and the GPU that
    /// drew them converts them into memory.
    #[test]
    #[ignore = "captures the session's screen"]
    fn streams_the_main_display_from_gpu_memory_to_a_software_encoder() {
        let (on_gpu, in_memory) = stream_through_the_gpu(true, true);
        assert!(on_gpu > 0, "frames came in GPU memory");
        assert_eq!(in_memory, 0, "no frame came through memory");
    }

    /// Streams the main display for three seconds, handing GPU frames to
    /// the encoder when `accept`, refusing them otherwise, and encoding in
    /// software when `software`. Checks the first keyframe shows the
    /// screen; returns how many frames came in GPU memory and how many in
    /// memory.
    fn stream_through_the_gpu(accept: bool, software: bool) -> (usize, usize) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::remote::linux::dmabuf::{DmaBufFrame, GpuFrames};
        use crate::remote::linux::encoder::{EncoderSettings, VideoEncoder};

        let mut backend = capture::detect().unwrap();
        let outputs = backend.outputs().unwrap();
        let output = super::super::display::choose(&outputs, None).unwrap();
        let (sender, units) = mpsc::channel();
        let settings = EncoderSettings {
            frames_per_second: 60,
            bitrate_bits_per_second: 8_000_000,
            scale_percent: 100,
            codec: meshrmm_protocol::Codec::H264,
            chroma: meshrmm_protocol::ChromaMode::Yuv420,
        };
        let sink = Arc::new(move |unit| {
            let _ = sender.send(unit);
        });
        let encoder = Arc::new(
            if software {
                VideoEncoder::start_in_software(settings, sink)
            } else {
                VideoEncoder::start(settings, sink)
            }
            .unwrap(),
        );
        let formats = encoder
            .dmabuf_formats()
            .expect("the encoder takes DMA-BUF frames");
        let (on_gpu, in_memory) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (gpu_frames, gpu_counted) = (Arc::clone(&encoder), Arc::clone(&on_gpu));
        let (frames, counted) = (Arc::clone(&encoder), Arc::clone(&in_memory));
        let mut stream = backend
            .start(
                &output,
                CaptureSettings {
                    frames_per_second: 60,
                    capture_cursor: true,
                    gpu: Some(GpuFrames {
                        formats,
                        sink: Arc::new(move |frame: &DmaBufFrame<'_>| {
                            gpu_counted.fetch_add(1, Ordering::SeqCst);
                            accept && gpu_frames.submit_dmabuf(frame)
                        }),
                    }),
                },
                Arc::new(move |frame: &RawFrame<'_>| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    frames.submit(frame);
                }),
            )
            .unwrap();
        let first = units.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(first.keyframe);
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let decoded = decoder
            .decode(&first.data)
            .unwrap()
            .expect("the keyframe decodes");
        let distinct = {
            use openh264::formats::YUVSource;
            let (width, height) = decoded.dimensions();
            let (stride, _, _) = decoded.strides();
            let mut seen = [false; 256];
            for row in decoded.y().chunks(stride).take(height) {
                row[..width]
                    .iter()
                    .for_each(|&y| seen[usize::from(y)] = true);
            }
            seen.iter().filter(|&&seen| seen).count()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut count = 1;
        while units
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .is_ok()
        {
            count += 1;
        }
        let (on_gpu, in_memory) = (
            on_gpu.load(Ordering::SeqCst),
            in_memory.load(Ordering::SeqCst),
        );
        eprintln!(
            "{count} encoded, {on_gpu} frames in GPU memory, {in_memory} in memory; the keyframe has {distinct} distinct luma values"
        );
        assert!(
            distinct > 8,
            "the keyframe shows the screen, not a flat colour"
        );
        assert!(stream.poll_ended().is_none());
        (on_gpu, in_memory)
    }

    #[test]
    fn scales_into_the_thumbnail_box_by_averaging() {
        let (width, height) = (1280_u32, 800_u32);
        let mut data = vec![0_u8; width as usize * height as usize * 4];
        // The left half white, in BGRx.
        for row in data.chunks_exact_mut(width as usize * 4) {
            row[..width as usize * 2].fill(255);
        }
        let (scaled_width, scaled_height, rgb) = scale(
            &RawFrame {
                data: &data,
                width,
                height,
                stride: width as usize * 4,
                layout: PixelLayout::Bgrx,
                timestamp_us: 0,
            },
            (MAX_WIDTH, MAX_HEIGHT),
        );
        assert_eq!((scaled_width, scaled_height), (640, 400));
        assert_eq!(&rgb[..3], &[255, 255, 255]);
        assert_eq!(&rgb[rgb.len() - 3..], &[0, 0, 0]);
    }
}
