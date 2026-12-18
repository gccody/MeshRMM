//! DMA-BUF frames for an encoder on an NVIDIA GPU: converted by `gl` on
//! the GPU NVENC encodes on and copied by CUDA into device memory NVENC
//! reads, so a frame goes from the compositor to the encoder without the
//! CPU touching its pixels. When the encoder is not reading device memory,
//! as after NVENC failed and OpenH264 took over, frames are read back
//! instead and converted on the CPU like any other.
use meshrmm_protocol::ChromaMode;

use super::gl::{Converter, Device};
use super::nvenc::{self, DevicePicture, GlCopy};
use super::{Picture, encoded_size};
use crate::remote::linux::dmabuf::{DmaBufFormat, DmaBufFrame};

pub(super) struct GpuInput {
    converter: Converter,
    copy: GlCopy,
    /// Frames read back, as RGBX.
    pixels: Vec<u8>,
}

impl GpuInput {
    /// Input on the GPU NVENC encodes on.
    pub(super) fn for_nvenc() -> anyhow::Result<Self> {
        Ok(Self {
            converter: Converter::new(&Device::Cuda(nvenc::CUDA_DEVICE))?,
            copy: GlCopy::default(),
            pixels: Vec::new(),
        })
    }

    pub(super) fn formats(&self) -> Vec<DmaBufFormat> {
        self.converter.formats().to_vec()
    }

    /// Converts `frame` into `picture`'s device memory, at its encoded
    /// size within `max`.
    pub(super) fn convert(
        &mut self,
        frame: &DmaBufFrame<'_>,
        picture: &mut Picture,
        grayscale: bool,
        chroma: ChromaMode,
        max: (u32, u32),
    ) -> anyhow::Result<()> {
        let (width, height) = encoded_size(frame.width, frame.height, max);
        if picture
            .device
            .as_ref()
            .is_none_or(|device| device.size() != (width, height, chroma))
        {
            // Free the old memory before taking more.
            picture.device = None;
            picture.device = Some(DevicePicture::new(width, height, chroma)?);
        }
        let device = picture.device.as_mut().expect("allocated above");
        let copy = &mut self.copy;
        self.converter
            .convert(frame, (width, height), chroma, grayscale, |planes| {
                device.copy_from(copy, planes)
            })?;
        picture.width = width as usize;
        picture.height = height as usize;
        picture.chroma = chroma;
        picture.timestamp_us = frame.timestamp_us;
        picture.on_device = true;
        Ok(())
    }

    /// Reads `frame` back as RGBX rows of `width * 4` bytes.
    pub(super) fn read(&mut self, frame: &DmaBufFrame<'_>) -> anyhow::Result<&[u8]> {
        self.converter.read(frame, &mut self.pixels)?;
        Ok(&self.pixels)
    }
}

impl Drop for GpuInput {
    fn drop(&mut self) {
        let copy = &mut self.copy;
        // The textures must still exist while CUDA lets go of them.
        let _ = self.converter.with_current(|| copy.unregister());
    }
}

/// Fills a test buffer on the GPU.
#[cfg(test)]
impl GpuInput {
    pub(super) fn fill(&mut self, frame: &DmaBufFrame<'_>, rgba: &[u8]) -> anyhow::Result<()> {
        self.converter.fill(frame, rgba)
    }
}

/// DMA-BUFs for tests, allocated with GBM on the NVIDIA GPU as a compositor
/// allocates its screencast buffers.
#[cfg(test)]
pub(super) mod gbm {
    use std::ffi::{c_int, c_void};
    use std::fs::File;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

    use anyhow::{Context, bail};

    use crate::remote::linux::dmabuf::{DRM_FORMAT_XRGB8888, DmaBufFrame, DmaBufPlane};

    const GBM_BO_USE_LINEAR: u32 = 1 << 4;
    const GBM_BO_TRANSFER_WRITE: u32 = 1 << 1;

    struct Api {
        _library: libloading::Library,
        create_device: unsafe extern "C" fn(c_int) -> *mut c_void,
        device_destroy: unsafe extern "C" fn(*mut c_void),
        bo_create: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void,
        bo_create_with_modifiers:
            unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32) -> *mut c_void,
        bo_destroy: unsafe extern "C" fn(*mut c_void),
        bo_map: unsafe extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            u32,
            u32,
            *mut u32,
            *mut *mut c_void,
        ) -> *mut c_void,
        bo_unmap: unsafe extern "C" fn(*mut c_void, *mut c_void),
        bo_get_fd: unsafe extern "C" fn(*mut c_void) -> c_int,
        bo_get_stride: unsafe extern "C" fn(*mut c_void) -> u32,
        bo_get_offset: unsafe extern "C" fn(*mut c_void, c_int) -> u32,
        bo_get_modifier: unsafe extern "C" fn(*mut c_void) -> u64,
    }

    /// An XRGB8888 buffer and the device it was allocated on.
    pub(in super::super) struct Buffer {
        api: Api,
        _node: File,
        device: *mut c_void,
        bo: *mut c_void,
        fd: OwnedFd,
        stride: u32,
        offset: u32,
        modifier: u64,
        width: u32,
        height: u32,
    }

    /// The render node of the NVIDIA GPU.
    fn nvidia_render_node() -> Option<std::path::PathBuf> {
        let entries = std::fs::read_dir("/sys/class/drm").ok()?;
        entries.filter_map(Result::ok).find_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let driver = std::fs::read_link(entry.path().join("device/driver")).ok()?;
            (name.starts_with("renderD") && driver.file_name()? == "nvidia")
                .then(|| std::path::Path::new("/dev/dri").join(name))
        })
    }

    impl Buffer {
        /// A buffer of `width` by `height`, linear or with `modifier`.
        pub(in super::super) fn new(
            width: u32,
            height: u32,
            modifier: Option<u64>,
        ) -> anyhow::Result<Self> {
            let node = nvidia_render_node().context("no NVIDIA render node")?;
            let node = File::options()
                .read(true)
                .write(true)
                .open(&node)
                .with_context(|| format!("could not open {}", node.display()))?;
            // SAFETY: loading libgbm runs its initializers only.
            let library = unsafe { libloading::Library::new("libgbm.so.1") }?;
            // SAFETY: each symbol has the signature its field gives.
            let api = unsafe {
                Api {
                    create_device: *library.get(b"gbm_create_device\0")?,
                    device_destroy: *library.get(b"gbm_device_destroy\0")?,
                    bo_create: *library.get(b"gbm_bo_create\0")?,
                    bo_create_with_modifiers: *library.get(b"gbm_bo_create_with_modifiers\0")?,
                    bo_destroy: *library.get(b"gbm_bo_destroy\0")?,
                    bo_map: *library.get(b"gbm_bo_map\0")?,
                    bo_unmap: *library.get(b"gbm_bo_unmap\0")?,
                    bo_get_fd: *library.get(b"gbm_bo_get_fd\0")?,
                    bo_get_stride: *library.get(b"gbm_bo_get_stride\0")?,
                    bo_get_offset: *library.get(b"gbm_bo_get_offset\0")?,
                    bo_get_modifier: *library.get(b"gbm_bo_get_modifier\0")?,
                    _library: library,
                }
            };
            // SAFETY: the node stays open as long as the device.
            let device = unsafe { (api.create_device)(node.as_raw_fd()) };
            if device.is_null() {
                bail!("GBM could not open the NVIDIA GPU");
            }
            // SAFETY: the device is open; the modifier outlives the call.
            let bo = unsafe {
                match modifier {
                    Some(modifier) => (api.bo_create_with_modifiers)(
                        device,
                        width,
                        height,
                        DRM_FORMAT_XRGB8888,
                        &modifier,
                        1,
                    ),
                    None => (api.bo_create)(
                        device,
                        width,
                        height,
                        DRM_FORMAT_XRGB8888,
                        GBM_BO_USE_LINEAR,
                    ),
                }
            };
            if bo.is_null() {
                // SAFETY: created above.
                unsafe { (api.device_destroy)(device) };
                bail!("GBM could not allocate a buffer with modifier {modifier:x?}");
            }
            // SAFETY: the buffer is valid.
            let fd = unsafe { (api.bo_get_fd)(bo) };
            if fd < 0 {
                // SAFETY: created above.
                unsafe {
                    (api.bo_destroy)(bo);
                    (api.device_destroy)(device);
                }
                bail!("GBM could not export the buffer");
            }
            // SAFETY: gbm_bo_get_fd returns a new descriptor the caller owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: the buffer is valid.
            let (stride, offset, modifier) = unsafe {
                (
                    (api.bo_get_stride)(bo),
                    (api.bo_get_offset)(bo, 0),
                    (api.bo_get_modifier)(bo),
                )
            };
            Ok(Self {
                api,
                _node: node,
                device,
                bo,
                fd,
                stride,
                offset,
                modifier,
                width,
                height,
            })
        }

        /// Fills a linear buffer with `pixels`, rows of blue, green, red and
        /// an unused byte, through a mapping.
        pub(in super::super) fn fill_mapped(&self, pixels: &[u8]) -> anyhow::Result<()> {
            let api = &self.api;
            let mut stride = 0;
            let mut map_data = std::ptr::null_mut();
            // SAFETY: the buffer is this device's; the out pointers are valid.
            let map = unsafe {
                (api.bo_map)(
                    self.bo,
                    0,
                    0,
                    self.width,
                    self.height,
                    GBM_BO_TRANSFER_WRITE,
                    &mut stride,
                    &mut map_data,
                )
            };
            if map.is_null() {
                bail!("GBM could not map the buffer");
            }
            let row = self.width as usize * 4;
            for (index, source) in pixels
                .chunks_exact(row)
                .take(self.height as usize)
                .enumerate()
            {
                // SAFETY: the mapping holds `height` rows of `stride` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        source.as_ptr(),
                        map.cast::<u8>().add(index * stride as usize),
                        row,
                    );
                }
            }
            // SAFETY: mapped above; unmapping writes the pixels back.
            unsafe { (api.bo_unmap)(self.bo, map_data) };
            Ok(())
        }

        /// Runs `run` with the buffer as a captured frame.
        pub(in super::super) fn with_frame<T>(&self, run: impl FnOnce(&DmaBufFrame<'_>) -> T) -> T {
            let planes = [DmaBufPlane {
                fd: self.fd.as_fd(),
                offset: self.offset,
                stride: self.stride,
            }];
            run(&DmaBufFrame {
                fourcc: DRM_FORMAT_XRGB8888,
                modifier: self.modifier,
                width: self.width,
                height: self.height,
                planes: &planes,
                timestamp_us: 7,
            })
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            // SAFETY: both were created by this buffer and nothing uses
            // them any more.
            unsafe {
                (self.api.bo_destroy)(self.bo);
                (self.api.device_destroy)(self.device);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::ChromaMode;

    use super::GpuInput;
    use super::gbm::Buffer;
    use crate::remote::linux::dmabuf::{
        DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XRGB8888,
    };
    use crate::remote::linux::encoder::{BandPool, Picture, PixelLayout, RawFrame};

    /// A desktop-like picture: gradients, and stripes of text-like detail,
    /// in rows of blue, green, red and an unused byte.
    pub(in super::super) fn desktop(width: usize, height: usize) -> Vec<u8> {
        let mut data = vec![0_u8; width * height * 4];
        for (index, pixel) in data.chunks_exact_mut(4).enumerate() {
            let (x, y) = (index % width, index / width);
            let text = if (x / 3 + y / 5) % 7 == 0 { 0 } else { 255 };
            pixel.copy_from_slice(&[
                (x * 255 / width) as u8,
                (y * 255 / height) as u8,
                if y % 40 < 20 { text } else { 90 },
                0,
            ]);
        }
        data
    }

    /// The GPU's input, or `None` without an NVIDIA GPU.
    fn gpu() -> Option<GpuInput> {
        GpuInput::for_nvenc()
            .inspect_err(|error| eprintln!("skipped: {error:#}"))
            .ok()
    }

    /// Buffers of `pixels` (as [`desktop`] lays them out) in the layouts a
    /// compositor allocates for the encoder: each family of tiled layouts
    /// the GPU offers, filled on the GPU, and a linear one, filled through
    /// a mapping, if the GPU offers linear.
    pub(in super::super) fn buffers(
        gpu: &mut GpuInput,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Vec<Buffer> {
        let modifiers: Vec<u64> = gpu
            .formats()
            .into_iter()
            .find(|format| format.fourcc == DRM_FORMAT_XRGB8888)
            .map(|format| format.modifiers)
            .unwrap_or_default();
        let rgba: Vec<u8> = pixels
            .chunks_exact(4)
            .flat_map(|bgrx| [bgrx[2], bgrx[1], bgrx[0], 255])
            .collect();
        let mut buffers = Vec::new();
        let mut families = Vec::new();
        for modifier in modifiers {
            // Modifiers that differ only in their lowest bits differ in
            // block height.
            if families.contains(&(modifier >> 4)) || modifier == DRM_FORMAT_MOD_INVALID {
                continue;
            }
            families.push(modifier >> 4);
            let made = if modifier == DRM_FORMAT_MOD_LINEAR {
                Buffer::new(width, height, None).and_then(|buffer| {
                    buffer.fill_mapped(pixels)?;
                    Ok(buffer)
                })
            } else {
                Buffer::new(width, height, Some(modifier)).and_then(|buffer| {
                    buffer.with_frame(|frame| gpu.fill(frame, &rgba))?;
                    Ok(buffer)
                })
            };
            match made {
                Ok(buffer) => buffers.push(buffer),
                Err(error) => eprintln!("no buffer with modifier {modifier:#x}: {error:#}"),
            }
        }
        buffers
    }

    /// The largest and the mean difference between two planes.
    fn differences(a: &[u8], b: &[u8]) -> (u8, f64) {
        assert_eq!(a.len(), b.len());
        let largest = a
            .iter()
            .zip(b)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        let total: u64 = a
            .iter()
            .zip(b)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        (largest, total as f64 / a.len().max(1) as f64)
    }

    #[test]
    fn the_gpu_converts_dmabuf_frames_as_the_cpu_does() {
        let Some(mut gpu) = gpu() else {
            return;
        };
        let (width, height) = (1920_u32, 1080_u32);
        let pixels = desktop(width as usize, height as usize);
        let buffers = buffers(&mut gpu, width, height, &pixels);
        assert!(!buffers.is_empty(), "no buffer could be made");
        let raw = RawFrame {
            data: &pixels,
            width,
            height,
            stride: width as usize * 4,
            layout: PixelLayout::Bgrx,
            timestamp_us: 7,
        };
        let pool = BandPool::new(4);
        for buffer in &buffers {
            let modifier = buffer.with_frame(|frame| frame.modifier);
            for (chroma, grayscale, max, scaled) in [
                (ChromaMode::Yuv420, false, (4096, 4096), false),
                (ChromaMode::Yuv444, false, (4096, 4096), false),
                (ChromaMode::Yuv420, true, (4096, 4096), false),
                (ChromaMode::Yuv420, false, (1280, 1280), true),
            ] {
                let mut expected = Picture::default();
                expected.convert(&raw, grayscale, chroma, max, &pool);
                let mut picture = Picture::default();
                buffer
                    .with_frame(|frame| gpu.convert(frame, &mut picture, grayscale, chroma, max))
                    .unwrap();
                assert!(picture.on_device);
                assert_eq!(picture.timestamp_us, 7);
                picture.download().unwrap();
                assert_eq!(
                    (picture.width, picture.height),
                    (expected.width, expected.height)
                );
                for (name, ours, theirs) in [
                    ("Y", &picture.y, &expected.y),
                    ("U", &picture.u, &expected.u),
                    ("V", &picture.v, &expected.v),
                ] {
                    let (largest, mean) = differences(ours, theirs);
                    let (largest_allowed, mean_allowed) =
                        if scaled { (64, 1.5) } else { (2, 0.25) };
                    assert!(
                        largest <= largest_allowed && mean <= mean_allowed,
                        "modifier {modifier:#x}, {chroma:?}, grayscale {grayscale}, scaled {scaled}: {name} differs by up to {largest}, {mean} on average"
                    );
                }
            }
        }
    }

    #[test]
    fn dmabuf_frames_read_back_as_they_were_drawn() {
        let Some(mut gpu) = gpu() else {
            return;
        };
        let (width, height) = (640_u32, 360_u32);
        let pixels = desktop(width as usize, height as usize);
        let buffers = buffers(&mut gpu, width, height, &pixels);
        assert!(!buffers.is_empty(), "no buffer could be made");
        for buffer in &buffers {
            let modifier = buffer.with_frame(|frame| frame.modifier);
            let read = buffer
                .with_frame(|frame| gpu.read(frame).map(<[u8]>::to_vec))
                .unwrap();
            assert_eq!(read.len(), pixels.len());
            let wrong = read
                .chunks_exact(4)
                .zip(pixels.chunks_exact(4))
                .filter(|(rgbx, bgrx)| [rgbx[0], rgbx[1], rgbx[2]] != [bgrx[2], bgrx[1], bgrx[0]])
                .count();
            assert_eq!(
                wrong, 0,
                "modifier {modifier:#x}: {wrong} pixels read back wrong"
            );
        }
    }
}
