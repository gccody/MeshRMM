//! DMA-BUF frames for the encoder, converted by `gl` on a GPU. A frame
//! takes the best of three routes this process has not seen fail:
//!
//! - `Device`: converted into the encoder's own GPU memory, so it goes from
//!   the compositor to the encoder without the CPU touching its pixels.
//!   With NVENC, into device memory CUDA copies the converted planes to;
//!   with VA-API, straight into a surface of the picture's own.
//! - `Memory`: converted on the GPU and its planes read back, for an
//!   encoder that reads memory, such as OpenH264: a third of the reading
//!   back an RGB frame takes, and no conversion on the CPU.
//! - `ReadBack`: read back as RGB and converted on the CPU like any frame
//!   in memory.
//!
//! The first frame a route takes in the process is also read back and
//! converted on the CPU, and the two pictures compared: a route whose
//! picture differs by more than the conversions' rounding, or that fails,
//! is not taken again by this process. A driver's quirk then costs speed,
//! never a wrong picture.
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use meshrmm_protocol::ChromaMode;

use super::gl::{Converter, Device};
use super::nvenc::{self, DevicePicture, GlCopy};
use super::vaapi::Surfaces;
use super::{BandPool, DeviceMemory, Picture, PictureFit, PixelLayout, RawFrame};
use crate::remote::linux::dmabuf::{DmaBufFormat, DmaBufFrame};

/// How a frame reaches the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    Device,
    Memory,
    ReadBack,
}

/// What this process knows of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Trust {
    #[default]
    Unchecked,
    Trusted,
    Failed,
}

/// What this process knows of a converter's routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Routes {
    device: Trust,
    memory: Trust,
}

impl Routes {
    /// The best route not known to fail: the device's when `device`, as
    /// when the encoder in use reads it, then memory, then reading back.
    fn choose(&self, device: bool) -> Route {
        if device && self.device != Trust::Failed {
            Route::Device
        } else if self.memory != Trust::Failed {
            Route::Memory
        } else {
            Route::ReadBack
        }
    }

    /// Whether `route`'s next picture is checked against the CPU's.
    fn unchecked(&self, route: Route) -> bool {
        match route {
            Route::Device => self.device == Trust::Unchecked,
            Route::Memory => self.memory == Trust::Unchecked,
            Route::ReadBack => false,
        }
    }

    /// Records whether `route` worked: a failure is final, and a success
    /// ends the checking.
    fn settle(&mut self, route: Route, worked: bool) {
        let trust = match route {
            Route::Device => &mut self.device,
            Route::Memory => &mut self.memory,
            Route::ReadBack => return,
        };
        if *trust != Trust::Failed {
            *trust = if worked {
                Trust::Trusted
            } else {
                Trust::Failed
            };
        }
    }
}

/// Routes by converter, for the life of the process.
static ROUTES: Mutex<Vec<(String, Routes)>> = Mutex::new(Vec::new());

/// The largest and the mean difference a converted plane may have from the
/// CPU's: rounding, and when the picture is scaled down, the GPU's
/// filtering, which samples differently between the pixels it blends.
pub(super) fn tolerance(scaled: bool) -> (u8, f64) {
    if scaled { (64, 1.5) } else { (2, 0.25) }
}

/// The largest and the mean difference between two planes.
pub(super) fn differences(a: &[u8], b: &[u8]) -> (u8, f64) {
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

/// Fails, saying how, when `ours` differs from `reference`, the CPU's
/// conversion of the same frame, by more than [`tolerance`] allows.
pub(super) fn compare(ours: &Picture, reference: &Picture, scaled: bool) -> Result<(), String> {
    let shape = |picture: &Picture| (picture.width, picture.height, picture.chroma);
    if shape(ours) != shape(reference) {
        return Err(format!(
            "the picture is {:?}, not {:?}",
            shape(ours),
            shape(reference)
        ));
    }
    let (largest_allowed, mean_allowed) = tolerance(scaled);
    for (name, a, b) in [
        ("luma", &ours.y, &reference.y),
        ("blue difference", &ours.u, &reference.u),
        ("red difference", &ours.v, &reference.v),
    ] {
        if a.len() != b.len() {
            return Err(format!(
                "its {name} has {} samples, not {}",
                a.len(),
                b.len()
            ));
        }
        let (largest, mean) = differences(a, b);
        if largest > largest_allowed || mean > mean_allowed {
            return Err(format!(
                "its {name} differs by up to {largest}, {mean:.3} on average"
            ));
        }
    }
    Ok(())
}

/// Where the `Device` route converts into.
enum Output {
    /// Device memory NVENC reads, which CUDA copies the planes into.
    Cuda(GlCopy),
    /// Surfaces a VA-API session encodes.
    Surfaces(Surfaces),
    /// None: the encoder reads memory.
    Memory,
}

pub(super) struct GpuInput {
    converter: Converter,
    /// The device's route's name, and the memory route's.
    names: (String, String),
    output: Output,
    /// Frames read back, as RGBX.
    pixels: Vec<u8>,
    /// The CPU's conversion of a frame, and a picture read back from the
    /// device, for checking a route.
    reference: Picture,
    downloaded: Picture,
}

impl GpuInput {
    fn new(device: Device, output: Output) -> anyhow::Result<Self> {
        let converter = Converter::new(&device)?;
        let kind = match output {
            Output::Cuda(_) => "NVENC",
            Output::Surfaces(_) => "VA-API",
            Output::Memory => "memory",
        };
        Ok(Self {
            converter,
            names: (format!("{device:?} to {kind}"), format!("{device:?}")),
            output,
            pixels: Vec::new(),
            reference: Picture::default(),
            downloaded: Picture::default(),
        })
    }

    /// Input on the GPU NVENC encodes on.
    pub(super) fn for_nvenc() -> anyhow::Result<Self> {
        Self::new(
            Device::Cuda(nvenc::CUDA_DEVICE),
            Output::Cuda(GlCopy::default()),
        )
    }

    /// Input on the GPU a VA-API session encodes on, converting into its
    /// surfaces.
    pub(super) fn for_vaapi(surfaces: Surfaces) -> anyhow::Result<Self> {
        let node = surfaces.render_node().to_owned();
        Self::new(Device::RenderNode(node), Output::Surfaces(surfaces))
    }

    /// Input for an encoder that reads memory, on the GPU of render node
    /// `node`.
    pub(super) fn on_render_node(node: &Path) -> anyhow::Result<Self> {
        Self::new(Device::RenderNode(node.to_owned()), Output::Memory)
    }

    /// Input for an encoder that reads memory, on the GPU that most likely
    /// draws the screen: the boot display's, then any other.
    pub(super) fn for_memory() -> anyhow::Result<Self> {
        let mut reasons = Vec::new();
        for node in render_nodes() {
            match Self::on_render_node(&node) {
                Ok(input) => return Ok(input),
                Err(error) => reasons.push(format!("{}: {error:#}", node.display())),
            }
        }
        if reasons.is_empty() {
            anyhow::bail!("there is no GPU render node (/dev/dri/renderD*)");
        }
        anyhow::bail!("{}", reasons.join("; "))
    }

    pub(super) fn formats(&self) -> Vec<DmaBufFormat> {
        self.converter.formats().to_vec()
    }

    /// What this process knows of the converter's routes.
    fn routes(&self) -> Routes {
        let known = ROUTES.lock().unwrap_or_else(|e| e.into_inner());
        let find = |name: &str| {
            known
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, routes)| *routes)
                .unwrap_or_default()
        };
        Routes {
            device: find(&self.names.0).device,
            memory: find(&self.names.1).memory,
        }
    }

    fn settle(&self, route: Route, worked: bool) {
        let name = match route {
            Route::Device => &self.names.0,
            Route::Memory => &self.names.1,
            Route::ReadBack => return,
        };
        let mut known = ROUTES.lock().unwrap_or_else(|e| e.into_inner());
        let index = match known.iter().position(|(known, _)| known == name) {
            Some(index) => index,
            None => {
                known.push((name.clone(), Routes::default()));
                known.len() - 1
            }
        };
        known[index].1.settle(route, worked);
    }

    /// Whether the `Device` route takes pictures in `chroma`.
    fn offers_device(&self, chroma: ChromaMode) -> bool {
        match self.output {
            Output::Cuda(_) => true,
            Output::Surfaces(_) => chroma == ChromaMode::Yuv420,
            Output::Memory => false,
        }
    }

    /// Converts `frame` into `picture` at the size `fit` gives it,
    /// by the best route that works: into the encoder's GPU memory when
    /// `device`, as when the encoder in use reads it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit(
        &mut self,
        frame: &DmaBufFrame<'_>,
        picture: &mut Picture,
        device: bool,
        chroma: ChromaMode,
        fit: PictureFit,
        pool: &BandPool,
    ) -> anyhow::Result<()> {
        loop {
            let routes = self.routes();
            let route = routes.choose(device && self.offers_device(chroma));
            let converted = match route {
                Route::Device => self.convert_on_device(frame, picture, chroma, fit),
                Route::Memory => self.convert_in_memory(frame, picture, chroma, fit),
                Route::ReadBack => {
                    return self.read_back(frame, picture, chroma, fit, pool);
                }
            };
            let checked = converted.and_then(|()| {
                if !routes.unchecked(route) {
                    return Ok(());
                }
                self.check(frame, picture, chroma, fit, pool)
            });
            match checked {
                Ok(()) => {
                    if routes.unchecked(route) {
                        tracing::info!(
                            ?route,
                            converter = %self.names.0,
                            "a DMA-BUF frame converted on the GPU matches the CPU's conversion"
                        );
                        self.settle(route, true);
                    }
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(
                        ?route,
                        converter = %self.names.0,
                        error = %format!("{error:#}"),
                        "converting DMA-BUF frames this way failed; this process will not again"
                    );
                    self.settle(route, false);
                }
            }
        }
    }

    /// Checks `picture`, converted from `frame`, against the CPU's
    /// conversion of the frame read back.
    fn check(
        &mut self,
        frame: &DmaBufFrame<'_>,
        picture: &Picture,
        chroma: ChromaMode,
        fit: PictureFit,
        pool: &BandPool,
    ) -> anyhow::Result<()> {
        let mut reference = std::mem::take(&mut self.reference);
        let read = self.read_back(frame, &mut reference, chroma, fit, pool);
        self.reference = reference;
        read?;
        let ours = match &picture.device {
            Some(device) if picture.on_device => {
                device.download(&mut self.downloaded)?;
                &self.downloaded
            }
            _ => picture,
        };
        let scaled =
            (picture.width as u32, picture.height as u32) != (frame.width & !1, frame.height & !1);
        compare(ours, &self.reference, scaled).map_err(|difference| {
            anyhow::anyhow!("the picture is not the CPU's conversion: {difference}")
        })
    }

    /// Converts `frame` into the encoder's GPU memory in `picture`.
    pub(super) fn convert_on_device(
        &mut self,
        frame: &DmaBufFrame<'_>,
        picture: &mut Picture,
        chroma: ChromaMode,
        fit: PictureFit,
    ) -> anyhow::Result<()> {
        let (width, height) = fit.size(frame.width, frame.height);
        match &mut self.output {
            Output::Cuda(copy) => {
                let fits = matches!(
                    &picture.device,
                    Some(DeviceMemory::Cuda(device)) if device.size() == (width, height, chroma)
                );
                if !fits {
                    // Free the old memory before taking more.
                    picture.device = None;
                    picture.device = Some(DeviceMemory::Cuda(DevicePicture::new(
                        width, height, chroma,
                    )?));
                }
                let Some(DeviceMemory::Cuda(device)) = picture.device.as_mut() else {
                    unreachable!("allocated above");
                };
                self.converter
                    .convert(frame, (width, height), chroma, |planes| {
                        device.copy_from(copy, planes)
                    })?;
            }
            Output::Surfaces(surfaces) => {
                anyhow::ensure!(chroma == ChromaMode::Yuv420, "VA-API encodes 4:2:0 only");
                let fits = matches!(
                    &picture.device,
                    Some(DeviceMemory::Surface(surface)) if surface.size() == (width, height)
                );
                if !fits {
                    if let Some(DeviceMemory::Surface(old)) = picture.device.take() {
                        self.converter.forget(old.key());
                    }
                    picture.device = Some(DeviceMemory::Surface(surfaces.picture(width, height)?));
                }
                let Some(DeviceMemory::Surface(surface)) = picture.device.as_ref() else {
                    unreachable!("made above");
                };
                let converter = &mut self.converter;
                surface.with_planes(|planes| {
                    converter.convert_into(frame, (width, height), surface.key(), planes)
                })?;
            }
            Output::Memory => anyhow::bail!("this converter has no GPU memory of the encoder's"),
        }
        picture.width = width as usize;
        picture.height = height as usize;
        picture.chroma = chroma;
        picture.timestamp_us = frame.timestamp_us;
        picture.on_device = true;
        Ok(())
    }

    /// Converts `frame` on the GPU into `picture`'s planes in memory.
    pub(super) fn convert_in_memory(
        &mut self,
        frame: &DmaBufFrame<'_>,
        picture: &mut Picture,
        chroma: ChromaMode,
        fit: PictureFit,
    ) -> anyhow::Result<()> {
        let (width, height) = fit.size(frame.width, frame.height);
        self.converter.convert_to_memory(
            frame,
            (width, height),
            chroma,
            [&mut picture.y, &mut picture.u, &mut picture.v],
        )?;
        picture.width = width as usize;
        picture.height = height as usize;
        picture.chroma = chroma;
        picture.timestamp_us = frame.timestamp_us;
        picture.on_device = false;
        Ok(())
    }

    /// Reads `frame` back and converts it on the CPU into `picture`.
    fn read_back(
        &mut self,
        frame: &DmaBufFrame<'_>,
        picture: &mut Picture,
        chroma: ChromaMode,
        fit: PictureFit,
        pool: &BandPool,
    ) -> anyhow::Result<()> {
        self.converter.read(frame, &mut self.pixels)?;
        picture.convert(
            &RawFrame {
                data: &self.pixels,
                width: frame.width,
                height: frame.height,
                stride: frame.width as usize * 4,
                layout: PixelLayout::Rgbx,
                timestamp_us: frame.timestamp_us,
            },
            chroma,
            fit,
            pool,
        );
        Ok(())
    }

    /// Reads `frame` back as RGBX rows of `width * 4` bytes.
    #[cfg(test)]
    pub(super) fn read(&mut self, frame: &DmaBufFrame<'_>) -> anyhow::Result<&[u8]> {
        self.converter.read(frame, &mut self.pixels)?;
        Ok(&self.pixels)
    }
}

impl Drop for GpuInput {
    fn drop(&mut self) {
        if let Output::Cuda(copy) = &mut self.output {
            // The textures must still exist while CUDA lets go of them.
            let _ = self.converter.with_current(|| copy.unregister());
        }
    }
}

impl DeviceMemory {
    /// Reads the picture back into `picture`'s planes.
    pub(super) fn download(&self, picture: &mut Picture) -> anyhow::Result<()> {
        match self {
            Self::Cuda(device) => device.download(picture),
            Self::Surface(surface) => surface.download(picture),
        }
    }
}

/// The render nodes, the boot display's GPU's first, then by number.
fn render_nodes() -> Vec<PathBuf> {
    let mut nodes: Vec<(bool, u32, PathBuf)> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let number = name.strip_prefix("renderD")?.parse().ok()?;
            let boot = std::fs::read_to_string(
                Path::new("/sys/class/drm")
                    .join(&name)
                    .join("device/boot_vga"),
            )
            .is_ok_and(|value| value.trim() == "1");
            Some((!boot, number, entry.path()))
        })
        .collect();
    nodes.sort();
    nodes.into_iter().map(|(_, _, path)| path).collect()
}

/// Fills a test buffer on the GPU, and says what the input does.
#[cfg(test)]
impl GpuInput {
    /// Whether the `Device` route converts into VA-API surfaces.
    pub(super) fn converts_into_surfaces(&self) -> bool {
        matches!(self.output, Output::Surfaces(_))
    }

    /// The render node of the VA-API surfaces converted into.
    pub(super) fn surfaces_node(&self) -> Option<PathBuf> {
        match &self.output {
            Output::Surfaces(surfaces) => Some(surfaces.render_node().to_owned()),
            _ => None,
        }
    }

    /// Whether this process checked the `Device` route and trusts it.
    pub(super) fn device_route_trusted(&self) -> bool {
        self.routes().device == Trust::Trusted
    }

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

    use crate::remote::linux::dmabuf::{DmaBufFrame, DmaBufPlane};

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

    /// A buffer and the device it was allocated on.
    pub(in super::super) struct Buffer {
        api: Api,
        fourcc: u32,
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
    pub(in super::super) fn nvidia_render_node() -> Option<std::path::PathBuf> {
        let entries = std::fs::read_dir("/sys/class/drm").ok()?;
        entries.filter_map(Result::ok).find_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let driver = std::fs::read_link(entry.path().join("device/driver")).ok()?;
            (name.starts_with("renderD") && driver.file_name()? == "nvidia")
                .then(|| std::path::Path::new("/dev/dri").join(name))
        })
    }

    impl Buffer {
        /// A buffer of `fourcc`, `width` by `height`, linear or with
        /// `modifier`.
        pub(in super::super) fn with_format(
            fourcc: u32,
            width: u32,
            height: u32,
            modifier: Option<u64>,
        ) -> anyhow::Result<Self> {
            let node = nvidia_render_node().context("no NVIDIA render node")?;
            Self::on(&node, fourcc, width, height, modifier)
        }

        /// A buffer of `fourcc`, `width` by `height`, linear or with
        /// `modifier`, on the GPU of render node `node`.
        pub(in super::super) fn on(
            node: &std::path::Path,
            fourcc: u32,
            width: u32,
            height: u32,
            modifier: Option<u64>,
        ) -> anyhow::Result<Self> {
            let node = File::options()
                .read(true)
                .write(true)
                .open(node)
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
                bail!("GBM could not open the GPU");
            }
            // SAFETY: the device is open; the modifier outlives the call.
            let bo = unsafe {
                match modifier {
                    Some(modifier) => {
                        (api.bo_create_with_modifiers)(device, width, height, fourcc, &modifier, 1)
                    }
                    None => (api.bo_create)(device, width, height, fourcc, GBM_BO_USE_LINEAR),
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
                fourcc,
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
                fourcc: self.fourcc,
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
pub(super) mod tests {
    use meshrmm_protocol::ChromaMode;

    use super::gbm::{Buffer, nvidia_render_node};
    use super::{
        GpuInput, Output, PictureFit, Route, Routes, Trust, compare, differences, tolerance,
    };
    use crate::remote::linux::dmabuf::{
        DRM_FORMAT_GR88, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_R8,
        DRM_FORMAT_RG88, DRM_FORMAT_XRGB8888, DmaBufFrame,
    };
    use crate::remote::linux::encoder::gl::Device;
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

    /// NVENC's input, or `None` without an NVIDIA GPU.
    fn gpu() -> Option<GpuInput> {
        GpuInput::for_nvenc()
            .inspect_err(|error| eprintln!("skipped: {error:#}"))
            .ok()
    }

    /// Every converter on the NVIDIA GPU, named: NVENC's on its CUDA
    /// device, and for memory on its render node, through EGL's device and
    /// through GBM's platform. Empty without an NVIDIA GPU.
    fn converters() -> Vec<(&'static str, GpuInput)> {
        let Some(node) = nvidia_render_node() else {
            eprintln!("skipped: no NVIDIA render node");
            return Vec::new();
        };
        [
            ("CUDA", GpuInput::for_nvenc()),
            (
                "render node",
                GpuInput::new(Device::RenderNode(node.clone()), Output::Memory),
            ),
            ("GBM", GpuInput::new(Device::Gbm(node), Output::Memory)),
        ]
        .into_iter()
        .filter_map(|(name, made)| match made {
            Ok(input) => Some((name, input)),
            Err(error) => {
                eprintln!("skipped {name}: {error:#}");
                None
            }
        })
        .collect()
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
        match nvidia_render_node() {
            Some(node) => buffers_on(&node, gpu, width, height, pixels),
            None => Vec::new(),
        }
    }

    /// As [`buffers`], on the GPU of render node `node`.
    pub(in super::super) fn buffers_on(
        node: &std::path::Path,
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
        for modifier in families(&modifiers) {
            let made = if modifier == DRM_FORMAT_MOD_LINEAR {
                Buffer::on(node, DRM_FORMAT_XRGB8888, width, height, None).and_then(|buffer| {
                    buffer.fill_mapped(pixels)?;
                    Ok(buffer)
                })
            } else {
                Buffer::on(node, DRM_FORMAT_XRGB8888, width, height, Some(modifier)).and_then(
                    |buffer| {
                        buffer.with_frame(|frame| gpu.fill(frame, &rgba))?;
                        Ok(buffer)
                    },
                )
            };
            match made {
                Ok(buffer) => buffers.push(buffer),
                Err(error) => eprintln!("no buffer with modifier {modifier:#x}: {error:#}"),
            }
        }
        buffers
    }

    /// One modifier of each family: modifiers that differ only in their
    /// lowest bits differ in block height.
    fn families(modifiers: &[u64]) -> Vec<u64> {
        let mut families: Vec<u64> = Vec::new();
        for &modifier in modifiers {
            if modifier != DRM_FORMAT_MOD_INVALID
                && !families.iter().any(|known| known >> 4 == modifier >> 4)
            {
                families.push(modifier);
            }
        }
        families
    }

    /// A frame of `pixels`, as the CPU converts it.
    fn raw(pixels: &[u8], width: u32, height: u32) -> RawFrame<'_> {
        RawFrame {
            data: pixels,
            width,
            height,
            stride: width as usize * 4,
            layout: PixelLayout::Bgrx,
            timestamp_us: 7,
        }
    }

    /// The cases each route is checked in: chroma, the largest picture, and
    /// whether that scales the frame down.
    const CASES: [(ChromaMode, (u32, u32), bool); 3] = [
        (ChromaMode::Yuv420, (4096, 4096), false),
        (ChromaMode::Yuv444, (4096, 4096), false),
        (ChromaMode::Yuv420, (1280, 1280), true),
    ];

    #[test]
    fn the_gpu_converts_dmabuf_frames_as_the_cpu_does() {
        let (width, height) = (1920_u32, 1080_u32);
        let pixels = desktop(width as usize, height as usize);
        let pool = BandPool::new(4);
        let mut tested = 0;
        for (name, mut gpu) in converters() {
            let buffers = buffers(&mut gpu, width, height, &pixels);
            assert!(!buffers.is_empty(), "{name}: no buffer could be made");
            let device = matches!(gpu.output, Output::Cuda(_));
            for buffer in &buffers {
                let modifier = buffer.with_frame(|frame| frame.modifier);
                for (chroma, max, scaled) in CASES {
                    let max = PictureFit::from(max);
                    let mut expected = Picture::default();
                    expected.convert(&raw(&pixels, width, height), chroma, max, &pool);
                    let label =
                        format!("{name}, modifier {modifier:#x}, {chroma:?}, scaled {scaled}");
                    let mut routes = vec![Route::Memory];
                    if device {
                        routes.push(Route::Device);
                    }
                    for route in routes {
                        let mut picture = Picture::default();
                        buffer
                            .with_frame(|frame| match route {
                                Route::Device => {
                                    gpu.convert_on_device(frame, &mut picture, chroma, max)
                                }
                                _ => gpu.convert_in_memory(frame, &mut picture, chroma, max),
                            })
                            .unwrap();
                        assert_eq!(picture.on_device, route == Route::Device, "{label}");
                        assert_eq!(picture.timestamp_us, 7);
                        picture.download().unwrap();
                        if let Err(difference) = compare(&picture, &expected, scaled) {
                            panic!("{label}, {route:?}: {difference}");
                        }
                        tested += 1;
                    }
                }
            }
        }
        eprintln!("{tested} conversions matched the CPU's");
    }

    #[test]
    fn dmabuf_frames_read_back_as_they_were_drawn() {
        let (width, height) = (640_u32, 360_u32);
        let pixels = desktop(width as usize, height as usize);
        for (name, mut gpu) in converters() {
            let buffers = buffers(&mut gpu, width, height, &pixels);
            assert!(!buffers.is_empty(), "{name}: no buffer could be made");
            for buffer in &buffers {
                let modifier = buffer.with_frame(|frame| frame.modifier);
                let read = buffer
                    .with_frame(|frame| gpu.read(frame).map(<[u8]>::to_vec))
                    .unwrap();
                assert_eq!(read.len(), pixels.len());
                let wrong = read
                    .chunks_exact(4)
                    .zip(pixels.chunks_exact(4))
                    .filter(|(rgbx, bgrx)| {
                        [rgbx[0], rgbx[1], rgbx[2]] != [bgrx[2], bgrx[1], bgrx[0]]
                    })
                    .count();
                assert_eq!(
                    wrong, 0,
                    "{name}, modifier {modifier:#x}: {wrong} pixels read back wrong"
                );
            }
        }
    }

    /// What VA-API zero-copy does on the GPU, done on buffers GBM allocates
    /// as a VA-API driver allocates a surface: an `R8` luma plane and a
    /// `GR88` chroma plane, larger than the picture as an encoder's surface
    /// aligned to its blocks is, drawn into through EGL in each layout the
    /// GPU draws into.
    #[test]
    fn the_gpu_converts_into_planes_another_driver_allocated() {
        let (width, height) = (1920_u32, 1080_u32);
        let coded = (1920_u32, 1088_u32);
        let pixels = desktop(width as usize, height as usize);
        let pool = BandPool::new(4);
        let Some(node) = nvidia_render_node() else {
            eprintln!("skipped: no NVIDIA render node");
            return;
        };
        let mut gpu = GpuInput::new(Device::RenderNode(node), Output::Memory).unwrap();
        let sources = buffers(&mut gpu, width, height, &pixels);
        let source = sources.first().expect("a source buffer");
        // The layouts the GPU draws R8 into, one of each family; linear is
        // allocated as such.
        let layouts: Vec<Option<u64>> =
            families(&gpu.converter.renderable_modifiers(DRM_FORMAT_R8))
                .into_iter()
                .map(|modifier| (modifier != DRM_FORMAT_MOD_LINEAR).then_some(modifier))
                .collect();
        let mut tested = 0;
        for (key, layout) in layouts.into_iter().enumerate() {
            let planes =
                Buffer::with_format(DRM_FORMAT_R8, coded.0, coded.1, layout).and_then(|luma| {
                    let chroma =
                        Buffer::with_format(DRM_FORMAT_GR88, coded.0 / 2, coded.1 / 2, layout)?;
                    Ok((luma, chroma))
                });
            let (luma, chroma) = match planes {
                Ok(planes) => planes,
                Err(error) => {
                    eprintln!("no planes with modifier {layout:x?}: {error:#}");
                    continue;
                }
            };
            {
                source
                    .with_frame(|frame| {
                        luma.with_frame(|luma| {
                            chroma.with_frame(|chroma| {
                                gpu.converter.convert_into(
                                    frame,
                                    (width, height),
                                    key as u64,
                                    [luma, chroma],
                                )
                            })
                        })
                    })
                    .unwrap();
                // Read the planes back as the encoder would see them, and
                // as the CPU would have converted the picture.
                let luma_read = luma.with_frame(|frame| gpu.read(frame).map(<[u8]>::to_vec));
                // A GPU that imports no GR88 reads the same bytes as RG88,
                // its channels the other way round.
                let chroma_read = chroma
                    .with_frame(|frame| gpu.read(frame).map(<[u8]>::to_vec))
                    .or_else(|_| {
                        chroma.with_frame(|frame| {
                            let swapped = DmaBufFrame {
                                fourcc: DRM_FORMAT_RG88,
                                ..*frame
                            };
                            let mut read = gpu.read(&swapped)?.to_vec();
                            read.chunks_exact_mut(4).for_each(|pixel| pixel.swap(0, 1));
                            anyhow::Ok(read)
                        })
                    });
                let (luma_read, chroma_read) = (luma_read.unwrap(), chroma_read.unwrap());
                let mut ours = Picture {
                    width: width as usize,
                    height: height as usize,
                    chroma: ChromaMode::Yuv420,
                    ..Picture::default()
                };
                for line in luma_read
                    .chunks_exact(coded.0 as usize * 4)
                    .take(height as usize)
                {
                    ours.y
                        .extend(line.chunks_exact(4).take(width as usize).map(|p| p[0]));
                }
                for line in chroma_read
                    .chunks_exact(coded.0 as usize / 2 * 4)
                    .take(height as usize / 2)
                {
                    for pixel in line.chunks_exact(4).take(width as usize / 2) {
                        ours.u.push(pixel[0]);
                        ours.v.push(pixel[1]);
                    }
                }
                let mut expected = Picture::default();
                expected.convert(
                    &raw(&pixels, width, height),
                    ChromaMode::Yuv420,
                    (4096, 4096).into(),
                    &pool,
                );
                if let Err(difference) = compare(&ours, &expected, false) {
                    panic!("planes with modifier {layout:x?}: {difference}");
                }
                // The rows below the picture repeat its last row.
                let last = &luma_read[(height as usize - 1) * coded.0 as usize * 4..]
                    [..width as usize * 4];
                let padding =
                    &luma_read[height as usize * coded.0 as usize * 4..][..width as usize * 4];
                let (largest, _) = differences(last, padding);
                assert!(
                    largest <= 1,
                    "the padding differs from the last row by {largest}"
                );
                eprintln!("planes with modifier {layout:x?}: as the CPU's");
                tested += 1;
            }
        }
        assert!(tested > 0, "no layout of planes could be drawn into");
        eprintln!("{tested} conversions into another driver's planes matched the CPU's");
    }

    /// Frames submitted take the best route, which the first frame checks
    /// against the CPU's conversion and the process then trusts.
    #[test]
    fn submitted_frames_take_the_best_route_once_checked() {
        let Some(mut gpu) = gpu() else {
            return;
        };
        let (width, height) = (1280_u32, 720_u32);
        let pixels = desktop(width as usize, height as usize);
        let buffers = buffers(&mut gpu, width, height, &pixels);
        let buffer = buffers.first().expect("a buffer");
        let pool = BandPool::new(4);
        for device in [true, false] {
            let mut picture = Picture::default();
            buffer
                .with_frame(|frame| {
                    gpu.submit(
                        frame,
                        &mut picture,
                        device,
                        ChromaMode::Yuv420,
                        (4096, 4096).into(),
                        &pool,
                    )
                })
                .unwrap();
            assert_eq!(picture.on_device, device);
            let routes = gpu.routes();
            let checked = if device { routes.device } else { routes.memory };
            assert_eq!(checked, Trust::Trusted, "device {device}");
        }
    }

    #[test]
    fn routes_fall_back_once_and_for_good() {
        let mut routes = Routes::default();
        assert_eq!(routes.choose(true), Route::Device);
        assert_eq!(routes.choose(false), Route::Memory);
        assert!(routes.unchecked(Route::Device));
        assert!(routes.unchecked(Route::Memory));
        assert!(!routes.unchecked(Route::ReadBack));
        // The device's picture differed: memory from now on.
        routes.settle(Route::Device, false);
        assert_eq!(routes.choose(true), Route::Memory);
        // A later success does not bring a failed route back.
        routes.settle(Route::Device, true);
        assert_eq!(routes.device, Trust::Failed);
        // Memory checks out once, and is not checked again.
        routes.settle(Route::Memory, true);
        assert!(!routes.unchecked(Route::Memory));
        assert_eq!(routes.choose(true), Route::Memory);
        routes.settle(Route::Memory, false);
        assert_eq!(routes.choose(true), Route::ReadBack);
        assert_eq!(routes.choose(false), Route::ReadBack);
        // Reading back is the last resort, and never fails for good.
        routes.settle(Route::ReadBack, false);
        assert_eq!(routes.choose(false), Route::ReadBack);
    }

    #[test]
    fn pictures_compare_within_the_conversions_rounding() {
        let picture = |luma: u8, chroma: u8| Picture {
            width: 4,
            height: 2,
            chroma: ChromaMode::Yuv420,
            y: vec![luma; 8],
            u: vec![chroma; 2],
            v: vec![chroma; 2],
            ..Picture::default()
        };
        let reference = picture(100, 128);
        assert!(compare(&picture(100, 128), &reference, false).is_ok());
        // Rounding: one or two everywhere passes, if the mean stays low.
        let mut close = picture(100, 128);
        close.y[3] = 102;
        assert!(compare(&close, &reference, false).is_ok());
        // Three off is a different picture, unless it was scaled.
        close.y[3] = 103;
        assert!(compare(&close, &reference, false).is_err());
        assert!(compare(&close, &reference, true).is_ok());
        // Off by one everywhere is a shift, not rounding.
        let shifted = picture(101, 128);
        let error = compare(&shifted, &reference, false).unwrap_err();
        assert!(error.contains("luma"), "{error}");
        // Swapped or garbled chroma, and the wrong shape.
        let mut swapped = picture(100, 128);
        swapped.u = vec![90; 2];
        let error = compare(&swapped, &reference, true).unwrap_err();
        assert!(error.contains("blue difference"), "{error}");
        let mut smaller = picture(100, 128);
        smaller.width = 2;
        assert!(compare(&smaller, &reference, true).is_err());
        assert_eq!(tolerance(false), (2, 0.25));
        assert_eq!(differences(&[1, 5, 9], &[1, 3, 9]), (2, 2.0 / 3.0));
    }

    /// The tiled buffers a compositor shows on the NVIDIA GPU, added as
    /// framebuffers on its card as a compositor adds them, and what the
    /// kernel tells a process that is not root of them: their layout, and
    /// no handle to their buffers. Nothing shows them.
    #[test]
    fn nvidia_kms_framebuffers_are_described_to_anyone() {
        use crate::remote::linux::kms::testing::{Framebuffer, card_of};
        let Some(node) = nvidia_render_node() else {
            eprintln!("skipped: no NVIDIA render node");
            return;
        };
        let card = card_of(&node).expect("the render node's card");
        let (width, height) = (640_u32, 360_u32);
        let pixels = desktop(width as usize, height as usize);
        let mut gpu = GpuInput::on_render_node(&node).unwrap();
        let root = is_root();
        let mut tested = 0;
        for buffer in buffers(&mut gpu, width, height, &pixels) {
            let (modifier, stride) =
                buffer.with_frame(|frame| (frame.modifier, frame.planes[0].stride));
            let framebuffer = match buffer.with_frame(|frame| Framebuffer::add(&card, frame)) {
                Ok(framebuffer) => framebuffer,
                // Compressed layouts are not shown: no plane scans them out.
                Err(error) => {
                    eprintln!("modifier {modifier:#x} is no framebuffer: {error:#}");
                    continue;
                }
            };
            assert_eq!(framebuffer.driver(), "nvidia-drm");
            let (fourcc, pitch, described, described_width, handed) =
                framebuffer.describe().unwrap();
            assert_eq!(fourcc, DRM_FORMAT_XRGB8888);
            assert_eq!(pitch, stride);
            assert_eq!(described, Some(modifier));
            assert_eq!(described_width, width);
            assert_eq!(
                handed, root,
                "modifier {modifier:#x}: handles given to root only"
            );
            if !root {
                let error = framebuffer.read().expect_err("no handle without root");
                assert!(format!("{error:#}").contains("needs root"), "{error:#}");
            }
            tested += 1;
        }
        assert!(tested > 0, "no framebuffer could be added");
        eprintln!(
            "{tested} framebuffers added on {}, described without handles",
            card.display()
        );
    }

    /// The coordinator's read of an NVIDIA screen, on framebuffers this
    /// test adds itself: their handles, exported as DMA-BUFs, converted as
    /// the login screen's helper converts them, through NVENC's input on
    /// the GPU and through the render node's read-back. Root only, as the
    /// coordinator is:
    ///
    /// ```text
    /// CARGO_BUILD_JOBS=8 cargo test -p meshrmm-agent --no-run 2>&1 | grep -o 'target/debug/deps/meshrmm_agent-[0-9a-f]*'
    /// sudo target/debug/deps/meshrmm_agent-<hash> --ignored --exact --nocapture \
    ///     remote::linux::encoder::gpu::tests::nvidia_kms_framebuffers_convert_on_the_gpu
    /// ```
    #[test]
    #[ignore = "reads framebuffers as root"]
    fn nvidia_kms_framebuffers_convert_on_the_gpu() {
        use std::os::fd::AsFd;

        use crate::remote::linux::dmabuf::DmaBufPlane;
        use crate::remote::linux::kms::testing::{Framebuffer, card_of};
        let node = nvidia_render_node().expect("an NVIDIA render node");
        let card = card_of(&node).expect("the render node's card");
        assert!(is_root(), "run as root");
        let (width, height) = (1920_u32, 1080_u32);
        let pixels = desktop(width as usize, height as usize);
        let pool = BandPool::new(4);
        let mut source = GpuInput::on_render_node(&node).unwrap();
        let mut nvenc = GpuInput::for_nvenc().unwrap();
        let mut memory = GpuInput::on_render_node(&node).unwrap();
        let mut tested = 0;
        for buffer in buffers(&mut source, width, height, &pixels) {
            let framebuffer = match buffer.with_frame(|frame| Framebuffer::add(&card, frame)) {
                Ok(framebuffer) => framebuffer,
                Err(error) => {
                    eprintln!("no framebuffer: {error:#}");
                    continue;
                }
            };
            let (info, fds) = framebuffer.read().unwrap();
            let modifier = info.modifier.expect("a modifier");
            assert!(
                !info.mappable,
                "nvidia-drm's buffers are not read through a mapping"
            );
            // As the helper builds the frame it hands the encoder.
            let planes: Vec<DmaBufPlane<'_>> = info
                .planes
                .iter()
                .zip(&fds)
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
                timestamp_us: 7,
            };
            for (chroma, max, scaled) in CASES {
                let max = PictureFit::from(max);
                let mut expected = Picture::default();
                expected.convert(&raw(&pixels, width, height), chroma, max, &pool);
                for (name, gpu, route) in [
                    ("NVENC", &mut nvenc, Route::Device),
                    ("render node", &mut memory, Route::Memory),
                ] {
                    assert!(
                        gpu.formats()
                            .iter()
                            .any(|format| format.fourcc == frame.fourcc
                                && format.modifiers.contains(&modifier)),
                        "{name} does not offer modifier {modifier:#x}"
                    );
                    let mut picture = Picture::default();
                    match route {
                        Route::Device => gpu.convert_on_device(&frame, &mut picture, chroma, max),
                        _ => gpu.convert_in_memory(&frame, &mut picture, chroma, max),
                    }
                    .unwrap();
                    picture.download().unwrap();
                    if let Err(difference) = compare(&picture, &expected, scaled) {
                        panic!("{name}, modifier {modifier:#x}, {chroma:?}: {difference}");
                    }
                    tested += 1;
                }
            }
        }
        assert!(tested > 0, "no framebuffer was read");
        eprintln!("{tested} conversions of framebuffers read as root matched the CPU's");
    }

    /// Run in a GNOME or KDE session on a computer with an NVIDIA GPU, with
    /// something moving on the screen and, to give the GPU a backlog,
    /// something heavy drawing: reads each captured frame as it arrives and
    /// again a little later. A frame that changed in between was handed over
    /// before the compositor had drawn it.
    ///
    /// `MESHRMM_STREAM_SECONDS` says how long to capture, and
    /// `MESHRMM_FRAMES_DIRECTORY` where to write the first frames that
    /// changed, as RGBX.
    #[test]
    #[ignore = "captures the session's screen"]
    fn captured_frames_are_finished_when_they_arrive() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use crate::remote::linux::capture::{self, CaptureSettings};
        use crate::remote::linux::dmabuf::GpuFrames;

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let gpu = gpu().expect("an NVIDIA GPU");
        let formats = gpu.formats().into();
        let gpu = Mutex::new(gpu);
        let directory = std::env::var_os("MESHRMM_FRAMES_DIRECTORY").map(std::path::PathBuf::from);
        let (frames, changed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (counted, differed) = (Arc::clone(&frames), Arc::clone(&changed));
        let mut backend = capture::detect().unwrap();
        let outputs = backend.outputs().unwrap();
        let output = crate::remote::linux::display::choose(&outputs, None).unwrap();
        let mut stream = backend
            .start(
                &output,
                CaptureSettings {
                    frames_per_second: 60,
                    capture_cursor: false,
                    gpu: Some(GpuFrames {
                        formats,
                        sink: Arc::new(move |frame: &DmaBufFrame<'_>| {
                            let mut gpu = gpu.lock().unwrap();
                            let early = gpu.read(frame).unwrap().to_vec();
                            std::thread::sleep(Duration::from_millis(12));
                            let late = gpu.read(frame).unwrap();
                            counted.fetch_add(1, Ordering::SeqCst);
                            if early != late {
                                let index = differed.fetch_add(1, Ordering::SeqCst);
                                if let Some(directory) = directory.as_ref().filter(|_| index < 40) {
                                    let size = format!("{}x{}", frame.width, frame.height);
                                    for (name, pixels) in [("early", &early[..]), ("late", late)] {
                                        let file = format!("{index:02}-{name}-{size}.rgbx");
                                        std::fs::write(directory.join(file), pixels).unwrap();
                                    }
                                }
                            }
                            true
                        }),
                    }),
                },
                Arc::new(|_: &RawFrame<'_>| panic!("a frame came through memory")),
            )
            .unwrap();
        let seconds = std::env::var("MESHRMM_STREAM_SECONDS")
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or(5);
        std::thread::sleep(Duration::from_secs(seconds));
        assert!(stream.poll_ended().is_none());
        let (frames, changed) = (
            frames.load(Ordering::SeqCst),
            changed.load(Ordering::SeqCst),
        );
        drop(stream);
        eprintln!("{changed} of {frames} frames changed after they arrived");
        assert!(frames > 0, "no frame came in GPU memory");
        assert_eq!(changed, 0, "frames were read before they were drawn");
    }

    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
}
