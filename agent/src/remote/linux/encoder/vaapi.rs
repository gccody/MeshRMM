//! Hardware encoding through VA-API, on Intel and AMD GPUs and any other
//! with a VA-API driver that encodes: H.264 or H.265, 4:2:0. libva
//! (`libva.so.2` and `libva-drm.so.2`) is loaded when first needed, so the
//! Agent runs, and encodes in software, on computers without it.
//!
//! The encoder opens the first render node (`/dev/dri/renderD*`) whose
//! driver encodes the codec at constant bitrate and takes the stream's own
//! parameter sets (`headers`), which say the stream is BT.709. It is
//! configured as the other platforms' encoders are: constant bitrate with a
//! single-frame buffer, no B-frames or reordering, one reference picture,
//! and keyframes only on request, each with the parameter sets before it.
//! Pictures converted on the CPU are copied into an NV12 surface of the
//! session's; the driver encodes from it into a reconstructed surface,
//! which the next picture refers to. A DMA-BUF frame is instead converted on
//! the GPU straight into a surface of the picture's own (`SurfacePicture`),
//! exported as DMA-BUFs (`vaExportSurfaceHandle`, its luma and chroma as
//! separate `R8` and `GR88` layers) and drawn into through EGL, and the
//! driver encodes from that surface: the frame never reaches memory.
mod headers;
mod sys;

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, bail};
use meshrmm_protocol::{ChromaMode, Codec};

use super::{Limits, Picture};
use crate::remote::linux::dmabuf::{
    DRM_FORMAT_GR88, DRM_FORMAT_NV12, DRM_FORMAT_R8, DmaBufFrame, DmaBufPlane,
};
use headers::{
    H264Profile, H264Slice, H264Stream, HevcSlice, HevcSliceType, HevcStream, HevcTools, Packed,
};

/// libva's functions, loaded once; the libraries stay loaded for the life
/// of the process.
struct Library {
    get_display_drm: sys::VaGetDisplayDrm,
    initialize: sys::VaInitialize,
    terminate: sys::VaTerminate,
    error_str: sys::VaErrorStr,
    set_error_callback: sys::VaSetMessageCallback,
    set_info_callback: sys::VaSetMessageCallback,
    query_vendor_string: sys::VaQueryVendorString,
    max_num_profiles: sys::VaMaxNum,
    max_num_entrypoints: sys::VaMaxNum,
    query_config_profiles: sys::VaQueryConfigProfiles,
    query_config_entrypoints: sys::VaQueryConfigEntrypoints,
    get_config_attributes: sys::VaGetConfigAttributes,
    create_config: sys::VaCreateConfig,
    destroy_config: sys::VaDestroyConfig,
    query_surface_attributes: sys::VaQuerySurfaceAttributes,
    create_surfaces: sys::VaCreateSurfaces,
    destroy_surfaces: sys::VaDestroySurfaces,
    create_context: sys::VaCreateContext,
    destroy_context: sys::VaDestroyContext,
    create_buffer: sys::VaCreateBuffer,
    destroy_buffer: sys::VaDestroyBuffer,
    map_buffer: sys::VaMapBuffer,
    unmap_buffer: sys::VaUnmapBuffer,
    begin_picture: sys::VaBeginPicture,
    render_picture: sys::VaRenderPicture,
    end_picture: sys::VaEndPicture,
    sync_surface: sys::VaSyncSurface,
    derive_image: sys::VaDeriveImage,
    create_image: sys::VaCreateImage,
    destroy_image: sys::VaDestroyImage,
    put_image: sys::VaPutImage,
    get_image: sys::VaGetImage,
    /// libva 2.1 and later.
    export_surface_handle: Option<sys::VaExportSurfaceHandle>,
    _va: libloading::Library,
    _drm: libloading::Library,
}

/// libva, or why it can't be used.
fn library() -> Result<&'static Library, &'static str> {
    static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| load().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(String::as_str)
}

fn load() -> anyhow::Result<Library> {
    // SAFETY: loading libva runs no code beyond its initializers, which are
    // safe to run in any process.
    let va = unsafe { libloading::Library::new("libva.so.2") }
        .context("VA-API (libva.so.2) is not installed")?;
    // SAFETY: as above.
    let drm = unsafe { libloading::Library::new("libva-drm.so.2") }
        .context("VA-API's DRM support (libva-drm.so.2) is not installed")?;
    // SAFETY: each symbol is looked up with the C signature va.h and
    // va_drm.h give it.
    unsafe {
        Ok(Library {
            get_display_drm: *drm.get(b"vaGetDisplayDRM\0")?,
            initialize: *va.get(b"vaInitialize\0")?,
            terminate: *va.get(b"vaTerminate\0")?,
            error_str: *va.get(b"vaErrorStr\0")?,
            set_error_callback: *va.get(b"vaSetErrorCallback\0")?,
            set_info_callback: *va.get(b"vaSetInfoCallback\0")?,
            query_vendor_string: *va.get(b"vaQueryVendorString\0")?,
            max_num_profiles: *va.get(b"vaMaxNumProfiles\0")?,
            max_num_entrypoints: *va.get(b"vaMaxNumEntrypoints\0")?,
            query_config_profiles: *va.get(b"vaQueryConfigProfiles\0")?,
            query_config_entrypoints: *va.get(b"vaQueryConfigEntrypoints\0")?,
            get_config_attributes: *va.get(b"vaGetConfigAttributes\0")?,
            create_config: *va.get(b"vaCreateConfig\0")?,
            destroy_config: *va.get(b"vaDestroyConfig\0")?,
            query_surface_attributes: *va.get(b"vaQuerySurfaceAttributes\0")?,
            create_surfaces: *va.get(b"vaCreateSurfaces\0")?,
            destroy_surfaces: *va.get(b"vaDestroySurfaces\0")?,
            create_context: *va.get(b"vaCreateContext\0")?,
            destroy_context: *va.get(b"vaDestroyContext\0")?,
            create_buffer: *va.get(b"vaCreateBuffer\0")?,
            destroy_buffer: *va.get(b"vaDestroyBuffer\0")?,
            map_buffer: *va.get(b"vaMapBuffer\0")?,
            unmap_buffer: *va.get(b"vaUnmapBuffer\0")?,
            begin_picture: *va.get(b"vaBeginPicture\0")?,
            render_picture: *va.get(b"vaRenderPicture\0")?,
            end_picture: *va.get(b"vaEndPicture\0")?,
            sync_surface: *va.get(b"vaSyncSurface\0")?,
            derive_image: *va.get(b"vaDeriveImage\0")?,
            create_image: *va.get(b"vaCreateImage\0")?,
            destroy_image: *va.get(b"vaDestroyImage\0")?,
            put_image: *va.get(b"vaPutImage\0")?,
            get_image: *va.get(b"vaGetImage\0")?,
            export_surface_handle: va
                .get(b"vaExportSurfaceHandle\0")
                .ok()
                .map(|symbol| *symbol),
            _va: va,
            _drm: drm,
        })
    }
}

/// libva's messages, which it would otherwise print, go to the log. Its
/// errors include drivers failing to load on GPUs that have none, such as
/// an NVIDIA GPU beside an Intel one, so they are not warnings.
unsafe extern "C" fn log_message(_: *mut c_void, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: libva passes a NUL-terminated message.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    tracing::debug!(target: "libva", "{}", message.trim_end());
}

/// An initialized VA display on one render node, terminated when dropped.
/// Sessions and the surfaces pictures are converted into share it: a
/// surface is encoded only on the display it belongs to.
struct Display {
    library: &'static Library,
    display: sys::VADisplay,
    path: PathBuf,
    /// Open for as long as the display uses it.
    _device: File,
}

// SAFETY: libva's drivers serialize calls on a display themselves (Intel's
// and Mesa's lock each entry point), as ffmpeg relies on when its decoding
// threads share one; each surface, context and buffer here is used by one
// thread at a time.
unsafe impl Send for Display {}
unsafe impl Sync for Display {}

/// The displays open, by render node, so a session opened while surfaces
/// of an earlier one's display live shares that display.
static DISPLAYS: Mutex<Vec<Weak<Display>>> = Mutex::new(Vec::new());

impl Display {
    /// The display on render node `path`: the open one, or a new one.
    fn shared(library: &'static Library, path: &Path) -> anyhow::Result<Arc<Self>> {
        let mut displays = DISPLAYS.lock().unwrap_or_else(|e| e.into_inner());
        displays.retain(|display| display.strong_count() > 0);
        if let Some(display) = displays
            .iter()
            .filter_map(Weak::upgrade)
            .find(|display| display.path == path)
        {
            return Ok(display);
        }
        let display = Arc::new(Self::open(library, path)?);
        displays.push(Arc::downgrade(&display));
        Ok(display)
    }

    fn open(library: &'static Library, path: &Path) -> anyhow::Result<Self> {
        let device = File::options()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("could not open {}", path.display()))?;
        // SAFETY: the descriptor is a render node, open until the display
        // is terminated.
        let display = unsafe { (library.get_display_drm)(device.as_raw_fd()) };
        if display.is_null() {
            bail!("libva could not use it");
        }
        let display = Self {
            library,
            display,
            path: path.to_owned(),
            _device: device,
        };
        // SAFETY: the display is valid, and the callback is a function that
        // lives as long as the process.
        unsafe {
            (library.set_error_callback)(display.display, Some(log_message), ptr::null_mut());
            (library.set_info_callback)(display.display, Some(log_message), ptr::null_mut());
        }
        let (mut major, mut minor) = (0, 0);
        // SAFETY: the display is valid; dropping it terminates it whether or
        // not this succeeds.
        let status = unsafe { (library.initialize)(display.display, &mut major, &mut minor) };
        display.check(status, "vaInitialize")?;
        Ok(display)
    }

    /// libva's name for `status`.
    fn describe(&self, status: sys::VAStatus) -> String {
        // SAFETY: vaErrorStr returns a static string for any status.
        let text = unsafe { (self.library.error_str)(status) };
        if text.is_null() {
            format!("VA-API error {status}")
        } else {
            // SAFETY: a non-null result is a NUL-terminated string.
            let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
            format!("{text} (VA-API error {status})")
        }
    }

    fn check(&self, status: sys::VAStatus, call: &str) -> anyhow::Result<()> {
        if status == sys::VA_STATUS_SUCCESS {
            Ok(())
        } else {
            bail!("{call} failed: {}", self.describe(status))
        }
    }

    fn vendor(&self) -> String {
        // SAFETY: the display is initialized; libva returns a string it
        // keeps, or null.
        let text = unsafe { (self.library.query_vendor_string)(self.display) };
        if text.is_null() {
            String::new()
        } else {
            // SAFETY: a non-null result is a NUL-terminated string.
            unsafe { CStr::from_ptr(text) }
                .to_string_lossy()
                .into_owned()
        }
    }

    fn profiles(&self) -> anyhow::Result<Vec<sys::VAProfile>> {
        // SAFETY: the display is initialized.
        let most = unsafe { (self.library.max_num_profiles)(self.display) }.max(0);
        let mut profiles = vec![0; most as usize];
        let mut count = 0;
        // SAFETY: `profiles` holds as many as the driver can list.
        let status = unsafe {
            (self.library.query_config_profiles)(self.display, profiles.as_mut_ptr(), &mut count)
        };
        self.check(status, "vaQueryConfigProfiles")?;
        profiles.truncate(count.clamp(0, most) as usize);
        Ok(profiles)
    }

    fn entrypoints(&self, profile: sys::VAProfile) -> anyhow::Result<Vec<sys::VAEntrypoint>> {
        // SAFETY: the display is initialized.
        let most = unsafe { (self.library.max_num_entrypoints)(self.display) }.max(0);
        let mut entrypoints = vec![0; most as usize];
        let mut count = 0;
        // SAFETY: `entrypoints` holds as many as the driver can list.
        let status = unsafe {
            (self.library.query_config_entrypoints)(
                self.display,
                profile,
                entrypoints.as_mut_ptr(),
                &mut count,
            )
        };
        self.check(status, "vaQueryConfigEntrypoints")?;
        entrypoints.truncate(count.clamp(0, most) as usize);
        Ok(entrypoints)
    }

    /// The values of `types` for the profile and entrypoint, each
    /// `VA_ATTRIB_NOT_SUPPORTED` where the driver has none.
    fn attributes<const N: usize>(
        &self,
        profile: sys::VAProfile,
        entrypoint: sys::VAEntrypoint,
        types: [c_int; N],
    ) -> anyhow::Result<[u32; N]> {
        let mut attributes = types.map(|type_| sys::VAConfigAttrib { type_, value: 0 });
        // SAFETY: the display is initialized and the array holds N
        // attributes.
        let status = unsafe {
            (self.library.get_config_attributes)(
                self.display,
                profile,
                entrypoint,
                attributes.as_mut_ptr(),
                N as c_int,
            )
        };
        self.check(status, "vaGetConfigAttributes")?;
        Ok(attributes.map(|attribute| attribute.value))
    }

    /// The width and height the driver aligns `config`'s surfaces to, when
    /// it says, as AMD's encoders do.
    fn surface_alignment(&self, config: sys::VAConfigID) -> Option<(u32, u32)> {
        let mut count: c_uint = 0;
        // SAFETY: the config is this display's; with no list, libva only
        // counts the attributes.
        let status = unsafe {
            (self.library.query_surface_attributes)(
                self.display,
                config,
                std::ptr::null_mut(),
                &mut count,
            )
        };
        if status != sys::VA_STATUS_SUCCESS {
            tracing::debug!(error = %self.describe(status), "vaQuerySurfaceAttributes failed");
            return None;
        }
        let mut attributes: Vec<sys::VASurfaceAttrib> = vec![sys::zeroed(); count as usize];
        // SAFETY: `attributes` holds `count` attributes.
        let status = unsafe {
            (self.library.query_surface_attributes)(
                self.display,
                config,
                attributes.as_mut_ptr(),
                &mut count,
            )
        };
        if status != sys::VA_STATUS_SUCCESS {
            tracing::debug!(error = %self.describe(status), "vaQuerySurfaceAttributes failed");
            return None;
        }
        attributes.truncate(count as usize);
        let attribute = attributes.iter().find(|attribute| {
            attribute.type_ == sys::VA_SURFACE_ATTRIB_ALIGNMENT_SIZE
                && attribute.value.type_ == sys::VA_GENERIC_VALUE_TYPE_INTEGER
        })?;
        // SAFETY: the value is an integer, as its type says.
        let value = unsafe { attribute.value.value.i } as u32;
        // Bits 0-3: log2 of the width's alignment; bits 4-7: the height's.
        Some((1 << (value & 0xf), 1 << ((value >> 4) & 0xf)))
    }

    /// A buffer holding the `length` bytes at `data`, which the driver
    /// copies.
    ///
    /// # Safety
    ///
    /// `data` must be readable for `length` bytes.
    unsafe fn buffer(
        &self,
        context: sys::VAContextID,
        type_: c_int,
        data: *const c_void,
        length: usize,
    ) -> anyhow::Result<sys::VABufferID> {
        let mut id = sys::VA_INVALID_ID;
        // SAFETY: the context is this display's; libva copies the data,
        // which it only reads, before this returns.
        let status = unsafe {
            (self.library.create_buffer)(
                self.display,
                context,
                type_,
                c_uint::try_from(length).context("a buffer too large for VA-API")?,
                1,
                data.cast_mut(),
                &mut id,
            )
        };
        self.check(status, "vaCreateBuffer")?;
        Ok(id)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: nothing of the display is used after this.
        unsafe { (self.library.terminate)(self.display) };
    }
}

/// What a driver offers the stream, found when the session opens.
#[derive(Debug, Clone, Copy)]
struct Capabilities {
    profile: sys::VAProfile,
    entrypoint: sys::VAEntrypoint,
    /// For H.264, the profile the stream is.
    h264_profile: H264Profile,
    /// The driver takes the slice headers too.
    packed_slices: bool,
    /// H.265 pictures after a keyframe are low-delay B, for drivers that
    /// encode no P slices.
    low_delay_b: bool,
    hevc_tools: HevcTools,
    /// What the coded width and height are multiples of.
    alignment: (u32, u32),
    max: (u32, u32),
}

/// The largest picture a driver that doesn't say takes.
const DEFAULT_MAX_SIZE: (u32, u32) = (4096, 4096);
/// The smallest picture asked of any driver; smaller ones are left to
/// software, or refused. Some drivers refuse less than 128 samples a side.
const MIN_SIZE: (u32, u32) = (128, 128);

/// The profiles that make each codec, best first.
fn profiles(codec: Codec) -> &'static [(sys::VAProfile, H264Profile)] {
    match codec {
        Codec::H264 => &[
            (sys::VA_PROFILE_H264_HIGH, H264Profile::High),
            (sys::VA_PROFILE_H264_MAIN, H264Profile::Main),
            (
                sys::VA_PROFILE_H264_CONSTRAINED_BASELINE,
                H264Profile::ConstrainedBaseline,
            ),
        ],
        // The H.264 profile is not used for H.265.
        Codec::H265 => &[(sys::VA_PROFILE_HEVC_MAIN, H264Profile::High)],
    }
}

fn entrypoint_name(entrypoint: sys::VAEntrypoint) -> &'static str {
    if entrypoint == sys::VA_ENTRYPOINT_ENC_SLICE_LP {
        "low-power"
    } else {
        "full"
    }
}

/// Finds an encoder for `codec` on `display`: the best profile, with the
/// full encoder before the low-power one, that encodes as the stream needs.
fn probe(display: &Display, codec: Codec) -> anyhow::Result<Capabilities> {
    let offered = display.profiles()?;
    let mut reasons = Vec::new();
    for &(profile, h264_profile) in profiles(codec) {
        if !offered.contains(&profile) {
            continue;
        }
        let entrypoints = display.entrypoints(profile)?;
        for entrypoint in [
            sys::VA_ENTRYPOINT_ENC_SLICE,
            sys::VA_ENTRYPOINT_ENC_SLICE_LP,
        ] {
            if !entrypoints.contains(&entrypoint) {
                continue;
            }
            match capabilities(display, codec, profile, h264_profile, entrypoint) {
                Ok(capabilities) => return Ok(capabilities),
                Err(error) => reasons.push(format!(
                    "{} encoder, profile {profile}: {error:#}",
                    entrypoint_name(entrypoint)
                )),
            }
        }
    }
    if reasons.is_empty() {
        bail!("its driver has no {codec:?} encoder");
    }
    bail!("{}", reasons.join("; "))
}

fn capabilities(
    display: &Display,
    codec: Codec,
    profile: sys::VAProfile,
    h264_profile: H264Profile,
    entrypoint: sys::VAEntrypoint,
) -> anyhow::Result<Capabilities> {
    let [
        formats,
        rate_control,
        packed,
        references,
        max_width,
        max_height,
        prediction,
        features,
        block_sizes,
    ] = display.attributes(
        profile,
        entrypoint,
        [
            sys::VA_CONFIG_ATTRIB_RT_FORMAT,
            sys::VA_CONFIG_ATTRIB_RATE_CONTROL,
            sys::VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
            sys::VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES,
            sys::VA_CONFIG_ATTRIB_MAX_PICTURE_WIDTH,
            sys::VA_CONFIG_ATTRIB_MAX_PICTURE_HEIGHT,
            sys::VA_CONFIG_ATTRIB_PREDICTION_DIRECTION,
            sys::VA_CONFIG_ATTRIB_ENC_HEVC_FEATURES,
            sys::VA_CONFIG_ATTRIB_ENC_HEVC_BLOCK_SIZES,
        ],
    )?;
    let supported = |value: u32| value != sys::VA_ATTRIB_NOT_SUPPORTED;
    if !supported(formats) || formats & sys::VA_RT_FORMAT_YUV420 == 0 {
        bail!("no 4:2:0 encoding");
    }
    if !supported(rate_control) || rate_control & sys::VA_RC_CBR == 0 {
        bail!("no constant bitrate");
    }
    if !supported(packed) || packed & sys::VA_ENC_PACKED_HEADER_SEQUENCE == 0 {
        bail!("its driver writes its own parameter sets, which don't say the stream is BT.709");
    }
    let low_delay_b = codec == Codec::H265
        && supported(prediction)
        && prediction & sys::VA_PREDICTION_DIRECTION_BI_NOT_EMPTY != 0;
    if supported(references) {
        let (list0, list1) = (references & 0xffff, references >> 16);
        if list0 < 1 || (low_delay_b && list1 < 1) {
            bail!("no reference pictures");
        }
    }
    let max = (
        if supported(max_width) {
            max_width
        } else {
            DEFAULT_MAX_SIZE.0
        },
        if supported(max_height) {
            max_height
        } else {
            DEFAULT_MAX_SIZE.1
        },
    );
    if max.0 < MIN_SIZE.0 || max.1 < MIN_SIZE.1 {
        bail!("its largest picture is {}x{}", max.0, max.1);
    }
    let (hevc_tools, block) = match codec {
        Codec::H264 => (HevcTools::default(), 16),
        Codec::H265 => hevc_tools(
            supported(features).then_some(features),
            supported(block_sizes).then_some(block_sizes),
        ),
    };
    Ok(Capabilities {
        profile,
        entrypoint,
        h264_profile,
        packed_slices: packed & sys::VA_ENC_PACKED_HEADER_SLICE != 0,
        low_delay_b,
        hevc_tools,
        alignment: (block, block),
        max,
    })
}

/// The H.265 tools to use, and the multiple of the coded size, from what
/// the driver says of its features and block sizes, as ffmpeg chooses
/// them. Without either, the defaults.
fn hevc_tools(features: Option<u32>, block_sizes: Option<u32>) -> (HevcTools, u32) {
    use sys::{VA_FEATURE_NOT_SUPPORTED, VA_FEATURE_REQUIRED, hevc_block_size, hevc_feature};
    let mut tools = HevcTools::default();
    if let Some(features) = features {
        let feature = |index| sys::two_bits(features, index);
        let usable = |index| feature(index) != VA_FEATURE_NOT_SUPPORTED;
        let required = |index| feature(index) == VA_FEATURE_REQUIRED;
        tools.amp = usable(hevc_feature::AMP);
        tools.sao = usable(hevc_feature::SAO);
        tools.temporal_mvp = usable(hevc_feature::TEMPORAL_MVP);
        // Smoothing blurs the edges of text; ffmpeg leaves it off too.
        tools.strong_intra_smoothing = required(hevc_feature::STRONG_INTRA_SMOOTHING);
        tools.sign_data_hiding = required(hevc_feature::SIGN_DATA_HIDING);
        tools.constrained_intra_pred = required(hevc_feature::CONSTRAINED_INTRA_PRED);
        // Transform skip suits text and lines.
        tools.transform_skip = usable(hevc_feature::TRANSFORM_SKIP);
        tools.cu_qp_delta = usable(hevc_feature::CU_QP_DELTA);
    }
    // Without block sizes, 16 as ffmpeg aligns.
    let mut alignment = 16;
    if let Some(block_sizes) = block_sizes {
        let size = |index| sys::two_bits(block_sizes, index) as u8;
        tools.log2_max_ctb = size(hevc_block_size::LOG2_MAX_CTB_MINUS3) + 3;
        tools.log2_min_cb = size(hevc_block_size::LOG2_MIN_CB_MINUS3) + 3;
        tools.log2_max_tb = size(hevc_block_size::LOG2_MAX_TB_MINUS2) + 2;
        tools.log2_min_tb = size(hevc_block_size::LOG2_MIN_TB_MINUS2) + 2;
        tools.max_transform_depth_inter = size(hevc_block_size::MAX_DEPTH_INTER);
        tools.max_transform_depth_intra = size(hevc_block_size::MAX_DEPTH_INTRA);
        alignment = 1 << tools.log2_min_cb;
    }
    // A driver that names its features changes the quantizer down to the
    // smallest coding block, as ffmpeg asks: some ignore quantizer changes
    // at the coding tree block alone.
    if features.is_some() && tools.cu_qp_delta {
        tools.cu_qp_delta_depth = tools.log2_max_ctb - tools.log2_min_cb;
    }
    (tools, alignment)
}

/// The render nodes, first first.
fn render_nodes() -> Vec<PathBuf> {
    let mut nodes: Vec<(u32, PathBuf)> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_prefix("renderD")?.parse().ok()?;
            Some((number, entry.path()))
        })
        .collect();
    nodes.sort();
    nodes.into_iter().map(|(_, path)| path).collect()
}

/// An encoding session on one GPU, opened and checked for the codec, and
/// initialized once the picture size is known.
pub(super) struct Session {
    codec: Codec,
    capabilities: Capabilities,
    config: sys::VAConfigID,
    running: Option<Box<Running>>,
    /// Dropped after the config and anything running on it.
    display: Arc<Display>,
}

// SAFETY: the session is used by one thread at a time, which libva allows
// from any thread.
unsafe impl Send for Session {}

/// The stream a running session encodes.
#[derive(Debug, Clone, Copy)]
enum Stream {
    H264(H264Stream),
    Hevc(HevcStream),
}

/// The picture the next one refers to.
#[derive(Debug, Clone, Copy)]
struct Reference {
    surface: sys::VASurfaceID,
    /// H.264's `frame_num`.
    frame_num: u32,
    poc: i32,
}

/// How pictures reach the input surface.
#[derive(Debug, Clone, Copy)]
enum Upload {
    /// Not tried yet.
    Unknown,
    /// Written into the surface's own memory, through an image derived
    /// from it.
    Derive,
    /// Written into an image of the session's, then copied into the surface.
    Put(sys::VAImage),
}

/// What an initialized session encodes with.
struct Running {
    width: u32,
    height: u32,
    /// The coded size: the surfaces'.
    coded: (u32, u32),
    stream: Stream,
    context: sys::VAContextID,
    input: sys::VASurfaceID,
    /// Each picture is reconstructed into one, alternately, and the next
    /// picture refers to it.
    reconstructed: [sys::VASurfaceID; 2],
    next: usize,
    output: sys::VABufferID,
    upload: Upload,
    reference: Option<Reference>,
    /// Pictures since the last IDR.
    since_idr: u32,
    /// The next IDR's `idr_pic_id`.
    idr_pic_id: u16,
    frames_per_second: u32,
    bits_per_second: u32,
    /// The rate changed since it was last sent.
    rate_changed: bool,
    /// One row of interleaved chroma.
    chroma_row: Vec<u8>,
}

/// How far apart drivers are told keyframes are. Keyframes come only when
/// the viewer asks, but some drivers divide by this, and rate control plans
/// with it; Sunshine streams with this value.
const INTRA_PERIOD: u32 = i16::MAX as u32;

/// Buffers for one picture, destroyed once it is encoded or has failed.
struct Buffers<'a> {
    display: &'a Display,
    ids: Vec<sys::VABufferID>,
}

impl Buffers<'_> {
    fn add(&mut self, context: sys::VAContextID, type_: c_int, bytes: &[u8]) -> anyhow::Result<()> {
        // SAFETY: `bytes` is readable for its length.
        let id = unsafe {
            self.display
                .buffer(context, type_, bytes.as_ptr().cast(), bytes.len())
        }?;
        self.ids.push(id);
        Ok(())
    }

    /// A buffer holding a `sys` structure. libva copies it as C does, so its
    /// padding is never read as Rust values.
    fn parameter<T: Copy>(
        &mut self,
        context: sys::VAContextID,
        type_: c_int,
        value: &T,
    ) -> anyhow::Result<()> {
        let data = ptr::from_ref(value).cast();
        // SAFETY: `value` is readable for its size.
        let id = unsafe { self.display.buffer(context, type_, data, size_of::<T>()) }?;
        self.ids.push(id);
        Ok(())
    }

    fn misc<T: Copy>(
        &mut self,
        context: sys::VAContextID,
        kind: u32,
        data: T,
    ) -> anyhow::Result<()> {
        let parameter = sys::VAEncMiscParameter { type_: kind, data };
        self.parameter(context, sys::VA_ENC_MISC_PARAMETER_BUFFER_TYPE, &parameter)
    }

    /// A packed header: its parameters, then its data.
    fn packed(
        &mut self,
        context: sys::VAContextID,
        kind: u32,
        header: &Packed,
    ) -> anyhow::Result<()> {
        let mut parameters: sys::VAEncPackedHeaderParameterBuffer = sys::zeroed();
        parameters.type_ = kind;
        parameters.bit_length = header.bits;
        parameters.has_emulation_bytes = 1;
        self.parameter(
            context,
            sys::VA_ENC_PACKED_HEADER_PARAMETER_BUFFER_TYPE,
            &parameters,
        )?;
        self.add(
            context,
            sys::VA_ENC_PACKED_HEADER_DATA_BUFFER_TYPE,
            &header.data,
        )
    }
}

impl Drop for Buffers<'_> {
    fn drop(&mut self) {
        for &id in &self.ids {
            // SAFETY: the buffer is this display's and no longer in use.
            unsafe { (self.display.library.destroy_buffer)(self.display.display, id) };
        }
    }
}

impl Session {
    /// Opens a session for `codec` on the first GPU whose VA-API driver
    /// encodes it as the stream needs. Fails without libva, a GPU or such
    /// an encoder.
    pub(super) fn open(codec: Codec, chroma: ChromaMode) -> anyhow::Result<Self> {
        if chroma != ChromaMode::Yuv420 {
            bail!("the VA-API encoder encodes 4:2:0 only");
        }
        let library = library().map_err(|error| anyhow::anyhow!("{error}"))?;
        let nodes = render_nodes();
        if nodes.is_empty() {
            bail!("there is no GPU render node (/dev/dri/renderD*)");
        }
        let mut reasons = Vec::new();
        for path in nodes {
            match Self::open_on(library, &path, codec) {
                Ok(session) => return Ok(session),
                Err(error) => reasons.push(format!("{}: {error:#}", path.display())),
            }
        }
        bail!(
            "no GPU encodes {codec:?} with VA-API ({})",
            reasons.join("; ")
        )
    }

    fn open_on(library: &'static Library, path: &Path, codec: Codec) -> anyhow::Result<Self> {
        let display = Display::shared(library, path)?;
        let capabilities = probe(&display, codec)?;
        let mut packed = sys::VA_ENC_PACKED_HEADER_SEQUENCE;
        if capabilities.packed_slices {
            packed |= sys::VA_ENC_PACKED_HEADER_SLICE;
        }
        let mut attributes = [
            sys::VAConfigAttrib {
                type_: sys::VA_CONFIG_ATTRIB_RT_FORMAT,
                value: sys::VA_RT_FORMAT_YUV420,
            },
            sys::VAConfigAttrib {
                type_: sys::VA_CONFIG_ATTRIB_RATE_CONTROL,
                value: sys::VA_RC_CBR,
            },
            sys::VAConfigAttrib {
                type_: sys::VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
                value: packed,
            },
        ];
        let mut config = sys::VA_INVALID_ID;
        // SAFETY: the display is initialized and the attributes are valid.
        let status = unsafe {
            (library.create_config)(
                display.display,
                capabilities.profile,
                capabilities.entrypoint,
                attributes.as_mut_ptr(),
                attributes.len() as c_int,
                &mut config,
            )
        };
        display.check(status, "vaCreateConfig")?;
        let mut capabilities = capabilities;
        if codec == Codec::H265
            && let Some((width, height)) = display.surface_alignment(config)
        {
            capabilities.alignment.0 = capabilities.alignment.0.max(width);
            capabilities.alignment.1 = capabilities.alignment.1.max(height);
        }
        let driver = display.vendor();
        tracing::info!(
            device = %path.display(),
            %driver,
            ?codec,
            profile = capabilities.profile,
            encoder = entrypoint_name(capabilities.entrypoint),
            packed_slices = capabilities.packed_slices,
            low_delay_b = capabilities.low_delay_b,
            max = ?capabilities.max,
            alignment = ?capabilities.alignment,
            "found a VA-API encoder"
        );
        Ok(Self {
            codec,
            capabilities,
            config,
            running: None,
            display,
        })
    }

    pub(super) fn limits(&self) -> Limits {
        Limits {
            max: self.capabilities.max,
            min: MIN_SIZE,
        }
    }

    /// What converting pictures on the GPU straight into surfaces this
    /// session, and the sessions after it on the same GPU, encode needs.
    pub(super) fn surfaces(&self) -> Surfaces {
        Surfaces {
            display: Arc::clone(&self.display),
            codec: self.codec,
            capabilities: self.capabilities,
        }
    }

    /// Whether the session encodes `picture`'s own surface: it is on the
    /// session's display, and of the size the session encodes.
    pub(super) fn takes(&self, picture: &SurfacePicture) -> bool {
        self.running.as_ref().is_some_and(|running| {
            Arc::ptr_eq(&picture.display, &self.display)
                && picture.coded == running.coded
                && picture.size == (running.width, running.height)
        })
    }

    /// Starts encoding `width` by `height` pictures. A session encodes one
    /// size; another size needs another session.
    pub(super) fn initialize(
        &mut self,
        width: u32,
        height: u32,
        frames_per_second: u32,
        bits_per_second: u32,
    ) -> anyhow::Result<()> {
        if self.running.is_some() {
            bail!("the VA-API session already encodes another size");
        }
        let Limits { max, min } = self.limits();
        if width > max.0 || height > max.1 || width < min.0 || height < min.1 {
            bail!(
                "VA-API encodes {:?} pictures from {}x{} to {}x{}, not {width}x{height}",
                self.codec,
                min.0,
                min.1,
                max.0,
                max.1
            );
        }
        let frames_per_second = frames_per_second.max(1);
        let bits_per_second = bits_per_second.max(1);
        let (stream, coded) = stream(
            self.codec,
            &self.capabilities,
            (width, height),
            frames_per_second,
            bits_per_second,
        );
        let mut running = Box::new(Running {
            width,
            height,
            coded,
            stream,
            context: sys::VA_INVALID_ID,
            input: sys::VA_INVALID_SURFACE,
            reconstructed: [sys::VA_INVALID_SURFACE; 2],
            next: 0,
            output: sys::VA_INVALID_ID,
            upload: Upload::Unknown,
            reference: None,
            since_idr: 0,
            idr_pic_id: 0,
            frames_per_second,
            bits_per_second,
            rate_changed: false,
            chroma_row: vec![0; coded.0 as usize],
        });
        let created = self.create(&mut running);
        // What was created is destroyed with the session.
        self.running = Some(running);
        created
    }

    /// Creates the surfaces, the context and the output buffer.
    fn create(&self, running: &mut Running) -> anyhow::Result<()> {
        let display = &*self.display;
        let library = display.library;
        let (width, height) = running.coded;
        let mut attribute = sys::VASurfaceAttrib {
            type_: sys::VA_SURFACE_ATTRIB_PIXEL_FORMAT,
            flags: sys::VA_SURFACE_ATTRIB_SETTABLE,
            value: sys::VAGenericValue {
                type_: sys::VA_GENERIC_VALUE_TYPE_INTEGER,
                value: sys::VAGenericValueUnion {
                    i: sys::VA_FOURCC_NV12 as i32,
                },
            },
        };
        let mut surfaces = [sys::VA_INVALID_SURFACE; 3];
        // SAFETY: the display is initialized; `surfaces` holds three IDs.
        let status = unsafe {
            (library.create_surfaces)(
                display.display,
                sys::VA_RT_FORMAT_YUV420,
                width,
                height,
                surfaces.as_mut_ptr(),
                3,
                &mut attribute,
                1,
            )
        };
        display.check(status, "vaCreateSurfaces")?;
        running.input = surfaces[0];
        running.reconstructed = [surfaces[1], surfaces[2]];
        // SAFETY: the config and the surfaces are this display's.
        let status = unsafe {
            (library.create_context)(
                display.display,
                self.config,
                width as c_int,
                height as c_int,
                sys::VA_PROGRESSIVE,
                running.reconstructed.as_mut_ptr(),
                2,
                &mut running.context,
            )
        };
        display.check(status, "vaCreateContext")?;
        // Room for a keyframe the size of the raw picture, which no
        // encoder's output nears.
        let size = width as usize * height as usize * 3 / 2 + 64 * 1024;
        let mut output = sys::VA_INVALID_ID;
        // SAFETY: the context is this display's; the buffer has no data
        // to copy.
        let status = unsafe {
            (library.create_buffer)(
                display.display,
                running.context,
                sys::VA_ENC_CODED_BUFFER_TYPE,
                c_uint::try_from(size).context("a picture too large for VA-API")?,
                1,
                ptr::null_mut(),
                &mut output,
            )
        };
        display.check(status, "vaCreateBuffer")?;
        running.output = output;
        Ok(())
    }

    /// Encodes `picture` into `output`, as a keyframe when `keyframe`.
    /// Returns whether the encoded picture is a keyframe.
    pub(super) fn encode(
        &mut self,
        picture: &Picture,
        keyframe: bool,
        output: &mut Vec<u8>,
    ) -> anyhow::Result<bool> {
        let Some(running) = self.running.as_mut() else {
            bail!("the VA-API session was not initialized");
        };
        if (picture.width as u32, picture.height as u32) != (running.width, running.height) {
            bail!("the picture is not the size the VA-API session encodes");
        }
        let display = &*self.display;
        // The picture's own surface, converted into on the GPU, or the
        // session's, which the picture is copied into.
        let input = match picture.surface() {
            Some(surface)
                if Arc::ptr_eq(&surface.display, &self.display)
                    && surface.coded == running.coded =>
            {
                surface.surface
            }
            Some(_) => bail!("the picture's surface is not one the VA-API session encodes"),
            None => {
                upload(display, running, picture)?;
                running.input
            }
        };
        let idr = keyframe || running.reference.is_none();
        if idr {
            running.since_idr = 0;
        }
        let current = running.reconstructed[running.next];
        let mut buffers = Buffers {
            display,
            ids: Vec::with_capacity(10),
        };
        add_parameters(&mut buffers, running, &self.capabilities, idr, current)?;
        let library = display.library;
        // SAFETY: the context, surfaces and buffers are this display's; the
        // buffers stay alive until the picture has ended.
        unsafe {
            let status = (library.begin_picture)(display.display, running.context, input);
            display.check(status, "vaBeginPicture")?;
            let status = (library.render_picture)(
                display.display,
                running.context,
                buffers.ids.as_mut_ptr(),
                buffers.ids.len() as c_int,
            );
            // A picture that began must end, whether or not it rendered.
            let ended = (library.end_picture)(display.display, running.context);
            display.check(status, "vaRenderPicture")?;
            display.check(ended, "vaEndPicture")?;
            let status = (library.sync_surface)(display.display, input);
            display.check(status, "vaSyncSurface")?;
        }
        drop(buffers);
        read_output(display, running.output, output)?;
        running.rate_changed = false;
        if idr {
            running.idr_pic_id = running.idr_pic_id.wrapping_add(1);
        }
        running.reference = Some(Reference {
            surface: current,
            frame_num: h264_frame_num(running.since_idr),
            poc: poc(&running.stream, running.since_idr),
        });
        running.since_idr = running.since_idr.wrapping_add(1);
        running.next ^= 1;
        Ok(idr)
    }

    /// Changes the bitrate without a keyframe, from the next picture.
    pub(super) fn set_bitrate(
        &mut self,
        frames_per_second: u32,
        bits_per_second: u32,
    ) -> anyhow::Result<()> {
        if let Some(running) = self.running.as_mut() {
            running.frames_per_second = frames_per_second.max(1);
            running.bits_per_second = bits_per_second.max(1);
            running.rate_changed = true;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let display = &*self.display;
        let library = display.library;
        // SAFETY: everything destroyed is this display's and no longer in
        // use; invalid IDs were never created.
        unsafe {
            if let Some(running) = self.running.take() {
                if let Upload::Put(image) = running.upload {
                    (library.destroy_image)(display.display, image.image_id);
                }
                if running.output != sys::VA_INVALID_ID {
                    (library.destroy_buffer)(display.display, running.output);
                }
                if running.context != sys::VA_INVALID_ID {
                    (library.destroy_context)(display.display, running.context);
                }
                let mut surfaces = [
                    running.input,
                    running.reconstructed[0],
                    running.reconstructed[1],
                ];
                if surfaces[0] != sys::VA_INVALID_SURFACE {
                    (library.destroy_surfaces)(display.display, surfaces.as_mut_ptr(), 3);
                }
            }
            (library.destroy_config)(display.display, self.config);
        }
    }
}

/// H.264's `frame_num` for the picture `since_idr` pictures after an IDR.
fn h264_frame_num(since_idr: u32) -> u32 {
    since_idr & ((1 << headers::H264_LOG2_MAX_FRAME_NUM) - 1)
}

/// The picture order count of the picture `since_idr` pictures after an
/// IDR: twice that in H.264, whose order count type 2 counts fields, and
/// that in H.265.
fn poc(stream: &Stream, since_idr: u32) -> i32 {
    let count = match stream {
        Stream::H264(_) => since_idr.wrapping_mul(2),
        Stream::Hevc(_) => since_idr,
    };
    (count & i32::MAX as u32) as i32
}

/// The rate control, buffer and frame rate parameters: constant bitrate
/// with a buffer of one frame, at least 16 KiB, as the other encoders have.
fn add_rate(buffers: &mut Buffers<'_>, running: &Running) -> anyhow::Result<()> {
    let (frames_per_second, bits_per_second) = (running.frames_per_second, running.bits_per_second);
    let frame_bits = bits_per_second
        .div_ceil(frames_per_second)
        .max(16 * 1024 * 8);
    let mut rate: sys::VAEncMiscParameterRateControl = sys::zeroed();
    rate.bits_per_second = bits_per_second;
    rate.target_percentage = 100;
    // The buffer's length in milliseconds.
    rate.window_size =
        (u64::from(frame_bits) * 1000 / u64::from(bits_per_second)).clamp(1, 1000) as u32;
    // A picture the rate control drops would leave the next with nothing
    // to refer to.
    rate.rc_flags = 1 << sys::RATE_CONTROL_DISABLE_FRAME_SKIP;
    let mut hrd: sys::VAEncMiscParameterHRD = sys::zeroed();
    hrd.buffer_size = frame_bits;
    hrd.initial_buffer_fullness = frame_bits;
    let mut frame_rate: sys::VAEncMiscParameterFrameRate = sys::zeroed();
    frame_rate.framerate = frames_per_second.min(0xffff);
    let context = running.context;
    buffers.misc(context, sys::VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL, rate)?;
    buffers.misc(context, sys::VA_ENC_MISC_PARAMETER_TYPE_HRD, hrd)?;
    buffers.misc(
        context,
        sys::VA_ENC_MISC_PARAMETER_TYPE_FRAME_RATE,
        frame_rate,
    )
}

/// Every buffer the picture is encoded with, in the order ffmpeg gives
/// them: the sequence's parameters and rate on a keyframe, the picture's,
/// the parameter sets on a keyframe, and the slice's.
fn add_parameters(
    buffers: &mut Buffers<'_>,
    running: &Running,
    capabilities: &Capabilities,
    idr: bool,
    current: sys::VASurfaceID,
) -> anyhow::Result<()> {
    let context = running.context;
    let reference = if idr { None } else { running.reference };
    let since_idr = running.since_idr;
    let poc = poc(&running.stream, since_idr);
    match &running.stream {
        Stream::H264(stream) => {
            let slice = H264Slice {
                idr,
                frame_num: h264_frame_num(since_idr),
                idr_pic_id: running.idr_pic_id,
            };
            if idr {
                let sequence = h264_sequence(stream, running);
                buffers.parameter(
                    context,
                    sys::VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE,
                    &sequence,
                )?;
            }
            if idr || running.rate_changed {
                add_rate(buffers, running)?;
            }
            let picture = h264_picture(stream, &slice, current, poc, reference, running.output);
            buffers.parameter(context, sys::VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE, &picture)?;
            if idr {
                buffers.packed(
                    context,
                    sys::VA_ENC_PACKED_HEADER_TYPE_SEQUENCE,
                    &stream.parameter_sets(),
                )?;
            }
            if capabilities.packed_slices {
                buffers.packed(
                    context,
                    sys::VA_ENC_PACKED_HEADER_TYPE_SLICE,
                    &stream.slice_header(&slice),
                )?;
            }
            let slice = h264_slice(stream, &slice, reference);
            buffers.parameter(context, sys::VA_ENC_SLICE_PARAMETER_BUFFER_TYPE, &slice)
        }
        Stream::Hevc(stream) => {
            let kind = if idr {
                HevcSliceType::I
            } else if capabilities.low_delay_b {
                HevcSliceType::LowDelayB
            } else {
                HevcSliceType::P
            };
            let slice = HevcSlice {
                kind,
                poc: poc as u32,
            };
            if idr {
                let sequence = hevc_sequence(stream, running);
                buffers.parameter(
                    context,
                    sys::VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE,
                    &sequence,
                )?;
            }
            if idr || running.rate_changed {
                add_rate(buffers, running)?;
            }
            let picture = hevc_picture(stream, &slice, current, reference, running.output);
            buffers.parameter(context, sys::VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE, &picture)?;
            if idr {
                buffers.packed(
                    context,
                    sys::VA_ENC_PACKED_HEADER_TYPE_SEQUENCE,
                    &stream.parameter_sets(),
                )?;
            }
            if capabilities.packed_slices {
                buffers.packed(
                    context,
                    sys::VA_ENC_PACKED_HEADER_TYPE_SLICE,
                    &stream.slice_header(&slice),
                )?;
            }
            let slice = hevc_slice(stream, &slice, reference);
            buffers.parameter(context, sys::VA_ENC_SLICE_PARAMETER_BUFFER_TYPE, &slice)
        }
    }
}

fn h264_sequence(stream: &H264Stream, running: &Running) -> sys::VAEncSequenceParameterBufferH264 {
    use sys::{h264_seq, h264_vui};
    let mut sequence: sys::VAEncSequenceParameterBufferH264 = sys::zeroed();
    sequence.level_idc = stream.level_idc;
    sequence.intra_period = INTRA_PERIOD;
    sequence.intra_idr_period = INTRA_PERIOD;
    sequence.ip_period = 1;
    sequence.bits_per_second = running.bits_per_second;
    sequence.max_num_ref_frames = 1;
    sequence.picture_width_in_mbs = stream.width_in_mbs() as u16;
    sequence.picture_height_in_mbs = stream.height_in_mbs() as u16;
    sequence.seq_fields = (1 << h264_seq::CHROMA_FORMAT_IDC)
        | (1 << h264_seq::FRAME_MBS_ONLY)
        | (1 << h264_seq::DIRECT_8X8_INFERENCE)
        | ((headers::H264_LOG2_MAX_FRAME_NUM - 4) << h264_seq::LOG2_MAX_FRAME_NUM_MINUS4)
        | (2 << h264_seq::PIC_ORDER_CNT_TYPE);
    let (right, bottom) = stream.crop();
    if right > 0 || bottom > 0 {
        sequence.frame_cropping_flag = 1;
        sequence.frame_crop_right_offset = right;
        sequence.frame_crop_bottom_offset = bottom;
    }
    sequence.vui_parameters_present_flag = 1;
    sequence.vui_fields = (1 << h264_vui::BITSTREAM_RESTRICTION)
        | (headers::LOG2_MAX_MV_LENGTH << h264_vui::LOG2_MAX_MV_LENGTH_HORIZONTAL)
        | (headers::LOG2_MAX_MV_LENGTH << h264_vui::LOG2_MAX_MV_LENGTH_VERTICAL)
        | (1 << h264_vui::MOTION_VECTORS_OVER_PIC_BOUNDARIES);
    // The frame rate, for drivers that read it here; the VUI has no timing.
    sequence.num_units_in_tick = 1;
    sequence.time_scale = running.frames_per_second * 2;
    sequence
}

fn h264_reference(reference: &Reference) -> sys::VAPictureH264 {
    sys::VAPictureH264 {
        picture_id: reference.surface,
        frame_idx: reference.frame_num,
        flags: sys::VA_PICTURE_H264_SHORT_TERM_REFERENCE,
        TopFieldOrderCnt: reference.poc,
        BottomFieldOrderCnt: reference.poc,
        va_reserved: [0; 4],
    }
}

fn h264_picture(
    stream: &H264Stream,
    slice: &H264Slice,
    current: sys::VASurfaceID,
    poc: i32,
    reference: Option<Reference>,
    output: sys::VABufferID,
) -> sys::VAEncPictureParameterBufferH264 {
    use sys::h264_pic;
    let mut picture: sys::VAEncPictureParameterBufferH264 = sys::zeroed();
    picture.CurrPic = sys::VAPictureH264 {
        picture_id: current,
        frame_idx: slice.frame_num,
        flags: 0,
        TopFieldOrderCnt: poc,
        BottomFieldOrderCnt: poc,
        va_reserved: [0; 4],
    };
    picture.ReferenceFrames = [sys::VAPictureH264::INVALID; 16];
    if let Some(reference) = &reference {
        picture.ReferenceFrames[0] = h264_reference(reference);
    }
    picture.coded_buf = output;
    picture.frame_num = slice.frame_num as u16;
    picture.pic_init_qp = headers::H264_PIC_INIT_QP;
    picture.pic_fields = (u32::from(slice.idr) << h264_pic::IDR_PIC)
        | (1 << h264_pic::REFERENCE_PIC)
        | (u32::from(stream.cabac) << h264_pic::ENTROPY_CODING_MODE)
        | (u32::from(stream.transform_8x8()) << h264_pic::TRANSFORM_8X8_MODE)
        | (1 << h264_pic::DEBLOCKING_FILTER_CONTROL_PRESENT);
    picture
}

fn h264_slice(
    stream: &H264Stream,
    slice: &H264Slice,
    reference: Option<Reference>,
) -> sys::VAEncSliceParameterBufferH264 {
    let mut parameters: sys::VAEncSliceParameterBufferH264 = sys::zeroed();
    parameters.num_macroblocks = stream.width_in_mbs() * stream.height_in_mbs();
    parameters.macroblock_info = sys::VA_INVALID_ID;
    parameters.slice_type = if slice.idr {
        headers::H264_SLICE_I
    } else {
        headers::H264_SLICE_P
    };
    parameters.idr_pic_id = slice.idr_pic_id;
    parameters.RefPicList0 = [sys::VAPictureH264::INVALID; 32];
    parameters.RefPicList1 = [sys::VAPictureH264::INVALID; 32];
    if let Some(reference) = &reference {
        parameters.RefPicList0[0] = h264_reference(reference);
    }
    parameters
}

fn hevc_sequence(stream: &HevcStream, running: &Running) -> sys::VAEncSequenceParameterBufferHEVC {
    use sys::{hevc_seq, hevc_vui};
    let tools = &stream.tools;
    let mut sequence: sys::VAEncSequenceParameterBufferHEVC = sys::zeroed();
    sequence.general_profile_idc = 1;
    sequence.general_level_idc = stream.level_idc;
    sequence.intra_period = INTRA_PERIOD;
    sequence.intra_idr_period = INTRA_PERIOD;
    sequence.ip_period = 1;
    sequence.bits_per_second = running.bits_per_second;
    sequence.pic_width_in_luma_samples = stream.coded_width as u16;
    sequence.pic_height_in_luma_samples = stream.coded_height as u16;
    sequence.seq_fields = (1 << hevc_seq::CHROMA_FORMAT_IDC)
        | (u32::from(tools.strong_intra_smoothing) << hevc_seq::STRONG_INTRA_SMOOTHING)
        | (u32::from(tools.amp) << hevc_seq::AMP)
        | (u32::from(tools.sao) << hevc_seq::SAMPLE_ADAPTIVE_OFFSET)
        | (u32::from(tools.temporal_mvp) << hevc_seq::SPS_TEMPORAL_MVP)
        | (1 << hevc_seq::LOW_DELAY_SEQ);
    sequence.log2_min_luma_coding_block_size_minus3 = tools.log2_min_cb - 3;
    sequence.log2_diff_max_min_luma_coding_block_size = tools.log2_max_ctb - tools.log2_min_cb;
    sequence.log2_min_transform_block_size_minus2 = tools.log2_min_tb - 2;
    sequence.log2_diff_max_min_transform_block_size = tools.log2_max_tb - tools.log2_min_tb;
    sequence.max_transform_hierarchy_depth_inter = tools.max_transform_depth_inter;
    sequence.max_transform_hierarchy_depth_intra = tools.max_transform_depth_intra;
    sequence.vui_parameters_present_flag = 1;
    sequence.vui_fields = (1 << hevc_vui::BITSTREAM_RESTRICTION)
        | (1 << hevc_vui::MOTION_VECTORS_OVER_PIC_BOUNDARIES)
        | (1 << hevc_vui::RESTRICTED_REF_PIC_LISTS)
        | (headers::LOG2_MAX_MV_LENGTH << hevc_vui::LOG2_MAX_MV_LENGTH_HORIZONTAL)
        | (headers::LOG2_MAX_MV_LENGTH << hevc_vui::LOG2_MAX_MV_LENGTH_VERTICAL);
    // The frame rate, for drivers that read it here; the VUI has no timing.
    sequence.vui_num_units_in_tick = 1;
    sequence.vui_time_scale = running.frames_per_second;
    sequence
}

fn hevc_reference(reference: &Reference) -> sys::VAPictureHEVC {
    sys::VAPictureHEVC {
        picture_id: reference.surface,
        pic_order_cnt: reference.poc,
        flags: sys::VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
        va_reserved: [0; 4],
    }
}

fn hevc_picture(
    stream: &HevcStream,
    slice: &HevcSlice,
    current: sys::VASurfaceID,
    reference: Option<Reference>,
    output: sys::VABufferID,
) -> sys::VAEncPictureParameterBufferHEVC {
    use sys::hevc_pic;
    let tools = &stream.tools;
    let mut picture: sys::VAEncPictureParameterBufferHEVC = sys::zeroed();
    picture.decoded_curr_pic = sys::VAPictureHEVC {
        picture_id: current,
        pic_order_cnt: slice.poc as i32,
        flags: 0,
        va_reserved: [0; 4],
    };
    picture.reference_frames = [sys::VAPictureHEVC::INVALID; 15];
    if let Some(reference) = &reference {
        picture.reference_frames[0] = hevc_reference(reference);
    }
    picture.coded_buf = output;
    // The picture before is the collocated one, when temporal motion
    // vector prediction is on.
    picture.collocated_ref_pic_index = if tools.temporal_mvp { 0 } else { 0xff };
    picture.diff_cu_qp_delta_depth = tools.cu_qp_delta_depth;
    picture.pic_init_qp = headers::HEVC_PIC_INIT_QP;
    picture.nal_unit_type = slice.nal_unit_type();
    // A low-delay B picture refers only to the one before, so it is coded
    // as a P picture, as ffmpeg codes it; only its slices are B.
    let coding_type = match slice.kind {
        HevcSliceType::I => 1,
        HevcSliceType::P | HevcSliceType::LowDelayB => 2,
    };
    picture.pic_fields = (u32::from(slice.idr()) << hevc_pic::IDR_PIC)
        | (coding_type << hevc_pic::CODING_TYPE)
        | (1 << hevc_pic::REFERENCE_PIC)
        | (u32::from(tools.sign_data_hiding) << hevc_pic::SIGN_DATA_HIDING)
        | (u32::from(tools.constrained_intra_pred) << hevc_pic::CONSTRAINED_INTRA_PRED)
        | (u32::from(tools.transform_skip) << hevc_pic::TRANSFORM_SKIP)
        | (u32::from(tools.cu_qp_delta) << hevc_pic::CU_QP_DELTA)
        | (1 << hevc_pic::LOOP_FILTER_ACROSS_SLICES);
    picture
}

fn hevc_slice(
    stream: &HevcStream,
    slice: &HevcSlice,
    reference: Option<Reference>,
) -> sys::VAEncSliceParameterBufferHEVC {
    use sys::hevc_slice;
    let tools = &stream.tools;
    let ctb = 1_u32 << tools.log2_max_ctb;
    let mut parameters: sys::VAEncSliceParameterBufferHEVC = sys::zeroed();
    parameters.num_ctu_in_slice =
        stream.coded_width.div_ceil(ctb) * stream.coded_height.div_ceil(ctb);
    parameters.slice_type = slice.kind.code();
    parameters.ref_pic_list0 = [sys::VAPictureHEVC::INVALID; 15];
    parameters.ref_pic_list1 = [sys::VAPictureHEVC::INVALID; 15];
    if let Some(reference) = &reference {
        parameters.ref_pic_list0[0] = hevc_reference(reference);
        if slice.kind == HevcSliceType::LowDelayB {
            parameters.ref_pic_list1[0] = hevc_reference(reference);
        }
    }
    parameters.max_num_merge_cand = headers::HEVC_MAX_MERGE_CANDIDATES;
    parameters.slice_fields = (1 << hevc_slice::LAST_SLICE_OF_PIC)
        | (u32::from(stream.slice_temporal_mvp(slice)) << hevc_slice::SLICE_TEMPORAL_MVP)
        | (u32::from(tools.sao) << hevc_slice::SLICE_SAO_LUMA)
        | (u32::from(tools.sao) << hevc_slice::SLICE_SAO_CHROMA)
        | (1 << hevc_slice::LOOP_FILTER_ACROSS_SLICES)
        | (1 << hevc_slice::COLLOCATED_FROM_L0);
    parameters
}

/// The stream a session encodes pictures of `size` as, and its coded
/// size, which its surfaces have.
fn stream(
    codec: Codec,
    capabilities: &Capabilities,
    (width, height): (u32, u32),
    frames_per_second: u32,
    bits_per_second: u32,
) -> (Stream, (u32, u32)) {
    match codec {
        Codec::H264 => {
            let stream = H264Stream::new(
                capabilities.h264_profile,
                width,
                height,
                frames_per_second,
                bits_per_second,
            );
            let coded = (stream.width_in_mbs() * 16, stream.height_in_mbs() * 16);
            (Stream::H264(stream), coded)
        }
        Codec::H265 => {
            let stream = HevcStream::new(
                width,
                height,
                capabilities.alignment,
                frames_per_second,
                bits_per_second,
                capabilities.hevc_tools,
            );
            let coded = (stream.coded_width, stream.coded_height);
            (Stream::Hevc(stream), coded)
        }
    }
}

/// Makes surfaces that sessions on one GPU encode, for pictures converted
/// on that GPU straight into them.
#[derive(Clone)]
pub(super) struct Surfaces {
    display: Arc<Display>,
    codec: Codec,
    capabilities: Capabilities,
}

/// Names each surface picture, for the converter that draws into it.
static SURFACE_KEYS: AtomicU64 = AtomicU64::new(1);

impl Surfaces {
    /// The render node of the GPU, which the converter must draw on.
    pub(super) fn render_node(&self) -> &Path {
        &self.display.path
    }

    /// A surface for a `width` by `height` picture, at the size a session
    /// encoding that size codes, exported to be drawn into.
    pub(super) fn picture(&self, width: u32, height: u32) -> anyhow::Result<SurfacePicture> {
        let display = &*self.display;
        let library = display.library;
        let export = library
            .export_surface_handle
            .context("libva is older than 2.1 and exports no surfaces")?;
        let (_, coded) = stream(self.codec, &self.capabilities, (width, height), 30, 1);
        let mut attributes = [
            sys::VASurfaceAttrib {
                type_: sys::VA_SURFACE_ATTRIB_PIXEL_FORMAT,
                flags: sys::VA_SURFACE_ATTRIB_SETTABLE,
                value: sys::VAGenericValue {
                    type_: sys::VA_GENERIC_VALUE_TYPE_INTEGER,
                    value: sys::VAGenericValueUnion {
                        i: sys::VA_FOURCC_NV12 as i32,
                    },
                },
            },
            sys::VASurfaceAttrib {
                type_: sys::VA_SURFACE_ATTRIB_USAGE_HINT,
                flags: sys::VA_SURFACE_ATTRIB_SETTABLE,
                value: sys::VAGenericValue {
                    type_: sys::VA_GENERIC_VALUE_TYPE_INTEGER,
                    value: sys::VAGenericValueUnion {
                        i: sys::VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER
                            | sys::VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT,
                    },
                },
            },
        ];
        let mut surface = sys::VA_INVALID_SURFACE;
        // SAFETY: the display is initialized; one surface ID is written.
        let status = unsafe {
            (library.create_surfaces)(
                display.display,
                sys::VA_RT_FORMAT_YUV420,
                coded.0,
                coded.1,
                &mut surface,
                1,
                attributes.as_mut_ptr(),
                attributes.len() as c_uint,
            )
        };
        display.check(status, "vaCreateSurfaces")?;
        let mut picture = SurfacePicture {
            display: Arc::clone(&self.display),
            surface,
            size: (width, height),
            coded,
            key: SURFACE_KEYS.fetch_add(1, Ordering::Relaxed),
            fds: Vec::new(),
            layers: Vec::new(),
        };
        let mut descriptor = sys::VADRMPRIMESurfaceDescriptor::default();
        // SAFETY: the surface is this display's; the descriptor is the
        // structure DRM_PRIME_2 fills in.
        let status = unsafe {
            export(
                display.display,
                surface,
                sys::VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                sys::VA_EXPORT_SURFACE_READ_WRITE | sys::VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                (&raw mut descriptor).cast(),
            )
        };
        display.check(status, "vaExportSurfaceHandle")?;
        // The descriptors are ours to close, whatever is wrong with them.
        for object in descriptor
            .objects
            .iter()
            .take((descriptor.num_objects as usize).min(4))
        {
            if object.fd >= 0 {
                // SAFETY: libva opened the descriptor for the caller.
                picture.fds.push(unsafe { OwnedFd::from_raw_fd(object.fd) });
            }
        }
        anyhow::ensure!(
            picture.fds.len() == descriptor.num_objects as usize,
            "libva exported {} objects with {} descriptors",
            descriptor.num_objects,
            picture.fds.len()
        );
        picture.layers = nv12_layers(&descriptor)?.to_vec();
        tracing::debug!(
            width,
            height,
            ?coded,
            layers = ?picture.layers,
            "exported a VA-API surface to convert pictures into"
        );
        Ok(picture)
    }
}

/// One plane of a surface's layer: the object it is in, its offset and its
/// pitch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayerPlane {
    object: usize,
    offset: u32,
    pitch: u32,
}

/// A layer of an exported NV12 surface, as an EGL image imports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layer {
    fourcc: u32,
    width: u32,
    height: u32,
    modifier: u64,
    /// The layer's planes: one, and a compressed layout's metadata after it.
    planes: Vec<LayerPlane>,
}

/// The luma (`R8`) and interleaved chroma (`GR88`) layers of an exported
/// NV12 surface. A driver that ignored the request for separate layers
/// gives one NV12 layer of two planes, which are split the same way.
fn nv12_layers(descriptor: &sys::VADRMPRIMESurfaceDescriptor) -> anyhow::Result<[Layer; 2]> {
    let (width, height) = (descriptor.width, descriptor.height);
    if descriptor.fourcc != sys::VA_FOURCC_NV12 {
        bail!("the surface is format {:#x}, not NV12", descriptor.fourcc);
    }
    let objects = descriptor.num_objects as usize;
    if objects == 0 || objects > 4 {
        bail!("the surface was exported as {objects} objects");
    }
    let plane = |layer: &sys::VADRMPRIMELayer, index: usize| -> anyhow::Result<LayerPlane> {
        let object = layer.object_index[index] as usize;
        if object >= objects {
            bail!("a plane is in object {object} of {objects}");
        }
        Ok(LayerPlane {
            object,
            offset: layer.offset[index],
            pitch: layer.pitch[index],
        })
    };
    let modifier = |plane: &LayerPlane| descriptor.objects[plane.object].drm_format_modifier;
    let chroma_size = (width.div_ceil(2), height.div_ceil(2));
    let layers = &descriptor.layers[..(descriptor.num_layers as usize).min(4)];
    match layers {
        [luma, chroma]
            if luma.drm_format == DRM_FORMAT_R8 && chroma.drm_format == DRM_FORMAT_GR88 =>
        {
            let mut made = Vec::new();
            for (layer, (width, height)) in [(luma, (width, height)), (chroma, chroma_size)] {
                let count = layer.num_planes as usize;
                if count == 0 || count > 4 {
                    bail!("a layer has {count} planes");
                }
                let planes = (0..count)
                    .map(|index| plane(layer, index))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                made.push(Layer {
                    fourcc: layer.drm_format,
                    width,
                    height,
                    modifier: modifier(&planes[0]),
                    planes,
                });
            }
            let [luma, chroma]: [Layer; 2] = made.try_into().expect("two layers");
            Ok([luma, chroma])
        }
        [composed] if composed.drm_format == DRM_FORMAT_NV12 && composed.num_planes == 2 => {
            let (luma, chroma) = (plane(composed, 0)?, plane(composed, 1)?);
            Ok([
                Layer {
                    fourcc: DRM_FORMAT_R8,
                    width,
                    height,
                    modifier: modifier(&luma),
                    planes: vec![luma],
                },
                Layer {
                    fourcc: DRM_FORMAT_GR88,
                    width: chroma_size.0,
                    height: chroma_size.1,
                    modifier: modifier(&chroma),
                    planes: vec![chroma],
                },
            ])
        }
        _ => bail!(
            "the surface's layers are {:x?}, not NV12's luma and chroma",
            layers
                .iter()
                .map(|layer| (layer.drm_format, layer.num_planes))
                .collect::<Vec<_>>()
        ),
    }
}

/// A picture's own NV12 surface, which it is converted into on the GPU and
/// encoded from, exported as DMA-BUFs to draw into.
pub(super) struct SurfacePicture {
    display: Arc<Display>,
    surface: sys::VASurfaceID,
    /// The picture's size, and the surface's.
    size: (u32, u32),
    coded: (u32, u32),
    /// Unique to this surface, for the converter that draws into it.
    key: u64,
    /// The exported objects.
    fds: Vec<OwnedFd>,
    /// Luma, then chroma.
    layers: Vec<Layer>,
}

// SAFETY: the surface belongs to the display, which any thread may use;
// one thread at a time uses the picture.
unsafe impl Send for SurfacePicture {}

impl SurfacePicture {
    /// The picture's size.
    pub(super) fn size(&self) -> (u32, u32) {
        self.size
    }

    pub(super) fn key(&self) -> u64 {
        self.key
    }

    /// Runs `draw` with the luma and chroma layers as DMA-BUF frames.
    pub(super) fn with_planes<T>(&self, draw: impl FnOnce([&DmaBufFrame<'_>; 2]) -> T) -> T {
        let planes = |layer: &Layer| -> Vec<DmaBufPlane<'_>> {
            layer
                .planes
                .iter()
                .map(|plane| DmaBufPlane {
                    fd: self.fds[plane.object].as_fd(),
                    offset: plane.offset,
                    stride: plane.pitch,
                })
                .collect()
        };
        let (luma_planes, chroma_planes) = (planes(&self.layers[0]), planes(&self.layers[1]));
        let frame = |layer: &Layer, planes| DmaBufFrame {
            fourcc: layer.fourcc,
            modifier: layer.modifier,
            width: layer.width,
            height: layer.height,
            planes,
            timestamp_us: 0,
        };
        let luma = frame(&self.layers[0], &luma_planes);
        let chroma = frame(&self.layers[1], &chroma_planes);
        draw([&luma, &chroma])
    }

    /// Reads the picture back from the surface into `picture`'s planes, as
    /// the driver will encode it.
    pub(super) fn download(&self, picture: &mut Picture) -> anyhow::Result<()> {
        let display = &*self.display;
        let library = display.library;
        // SAFETY: the surface is this display's.
        let status = unsafe { (library.sync_surface)(display.display, self.surface) };
        display.check(status, "vaSyncSurface")?;
        let mut image: sys::VAImage = sys::zeroed();
        // The surface's own memory, where the driver lets an image be
        // derived from it; otherwise a copy.
        // SAFETY: the surface is this display's; `image` is an out value.
        let derived = unsafe { (library.derive_image)(display.display, self.surface, &mut image) };
        if derived != sys::VA_STATUS_SUCCESS || image.format.fourcc != sys::VA_FOURCC_NV12 {
            if derived == sys::VA_STATUS_SUCCESS {
                // SAFETY: derived above, unmapped.
                unsafe { (library.destroy_image)(display.display, image.image_id) };
            }
            let mut format: sys::VAImageFormat = sys::zeroed();
            format.fourcc = sys::VA_FOURCC_NV12;
            format.byte_order = sys::VA_LSB_FIRST;
            format.bits_per_pixel = 12;
            // SAFETY: the display is initialized; `image` is an out value.
            let status = unsafe {
                (library.create_image)(
                    display.display,
                    &mut format,
                    self.coded.0 as c_int,
                    self.coded.1 as c_int,
                    &mut image,
                )
            };
            display.check(status, "vaCreateImage")?;
            // SAFETY: the surface and the image are this display's, and of
            // the same size.
            let status = unsafe {
                (library.get_image)(
                    display.display,
                    self.surface,
                    0,
                    0,
                    self.coded.0,
                    self.coded.1,
                    image.image_id,
                )
            };
            if let Err(error) = display.check(status, "vaGetImage") {
                // SAFETY: created above.
                unsafe { (library.destroy_image)(display.display, image.image_id) };
                return Err(error);
            }
        }
        let read = (|| {
            let mut mapped = ptr::null_mut();
            // SAFETY: the image's buffer is this display's.
            let status = unsafe { (library.map_buffer)(display.display, image.buf, &mut mapped) };
            display.check(status, "vaMapBuffer")?;
            anyhow::ensure!(!mapped.is_null(), "vaMapBuffer gave no memory");
            // SAFETY: a mapped image's buffer holds `data_size` bytes until
            // it is unmapped.
            let data = unsafe {
                std::slice::from_raw_parts(mapped.cast::<u8>(), image.data_size as usize)
            };
            let split = split_nv12(
                data,
                [
                    (image.offsets[0] as usize, image.pitches[0] as usize),
                    (image.offsets[1] as usize, image.pitches[1] as usize),
                ],
                self.size,
                picture,
            );
            // SAFETY: mapped above.
            let status = unsafe { (library.unmap_buffer)(display.display, image.buf) };
            split?;
            display.check(status, "vaUnmapBuffer")
        })();
        // SAFETY: the image is this display's and unmapped.
        unsafe { (library.destroy_image)(display.display, image.image_id) };
        read
    }
}

impl Drop for SurfacePicture {
    fn drop(&mut self) {
        let mut surface = self.surface;
        // SAFETY: the surface is this display's and nothing encodes or
        // reads it any more; the exported descriptors close after it.
        unsafe { (self.display.library.destroy_surfaces)(self.display.display, &mut surface, 1) };
    }
}

/// Reads a `width` by `height` picture out of NV12 `data`, whose luma and
/// interleaved chroma planes start at the offsets with the pitches given,
/// into `picture`'s planes.
fn split_nv12(
    data: &[u8],
    [(luma_offset, luma_pitch), (chroma_offset, chroma_pitch)]: [(usize, usize); 2],
    (width, height): (u32, u32),
    picture: &mut Picture,
) -> anyhow::Result<()> {
    let (width, height) = (width as usize, height as usize);
    let fits = |offset: usize, pitch: usize, rows: usize| {
        pitch >= width && rows > 0 && offset + pitch * (rows - 1) + width <= data.len()
    };
    if width < 2 || height < 2 || !fits(luma_offset, luma_pitch, height) {
        bail!("the surface's luma does not hold a {width}x{height} picture");
    }
    if !fits(chroma_offset, chroma_pitch, height / 2) {
        bail!("the surface's chroma does not hold a {width}x{height} picture");
    }
    picture.width = width;
    picture.height = height;
    picture.chroma = ChromaMode::Yuv420;
    picture.y.clear();
    for row in 0..height {
        picture
            .y
            .extend_from_slice(&data[luma_offset + row * luma_pitch..][..width]);
    }
    picture.u.clear();
    picture.v.clear();
    for row in 0..height / 2 {
        let line = &data[chroma_offset + row * chroma_pitch..][..width];
        for pair in line.chunks_exact(2) {
            picture.u.push(pair[0]);
            picture.v.push(pair[1]);
        }
    }
    Ok(())
}

/// Copies `picture` into the session's NV12 input surface, padding the
/// coded size beyond it with its edges. Writes into the surface where the
/// driver lets an image be derived from it, and otherwise through an image
/// of the session's own.
fn upload(display: &Display, running: &mut Running, picture: &Picture) -> anyhow::Result<()> {
    let library = display.library;
    if !matches!(running.upload, Upload::Put(_)) {
        let mut image: sys::VAImage = sys::zeroed();
        // SAFETY: the surface is this display's; `image` is an out value.
        let status = unsafe { (library.derive_image)(display.display, running.input, &mut image) };
        if status == sys::VA_STATUS_SUCCESS {
            let written = if image.format.fourcc == sys::VA_FOURCC_NV12 {
                Some(write_nv12(display, &image, running, picture))
            } else {
                None
            };
            // SAFETY: the image was derived above and is no longer mapped.
            unsafe { (library.destroy_image)(display.display, image.image_id) };
            if let Some(written) = written {
                running.upload = Upload::Derive;
                return written;
            }
        }
        if matches!(running.upload, Upload::Derive) {
            display.check(status, "vaDeriveImage")?;
            bail!("the input surface is no longer NV12");
        }
        let mut format: sys::VAImageFormat = sys::zeroed();
        format.fourcc = sys::VA_FOURCC_NV12;
        format.byte_order = sys::VA_LSB_FIRST;
        format.bits_per_pixel = 12;
        let mut image: sys::VAImage = sys::zeroed();
        let (width, height) = running.coded;
        // SAFETY: the display is initialized; `image` is an out value.
        let status = unsafe {
            (library.create_image)(
                display.display,
                &mut format,
                width as c_int,
                height as c_int,
                &mut image,
            )
        };
        display.check(status, "vaCreateImage")?;
        running.upload = Upload::Put(image);
    }
    let Upload::Put(image) = running.upload else {
        unreachable!("the image was just created");
    };
    write_nv12(display, &image, running, picture)?;
    let (width, height) = running.coded;
    // SAFETY: the surface and the image are this display's and the image is
    // unmapped.
    let status = unsafe {
        (library.put_image)(
            display.display,
            running.input,
            image.image_id,
            0,
            0,
            width,
            height,
            0,
            0,
            width,
            height,
        )
    };
    display.check(status, "vaPutImage")
}

/// Writes `picture` into the NV12 `image` of the coded size, its last
/// column and row repeated to fill it.
fn write_nv12(
    display: &Display,
    image: &sys::VAImage,
    running: &mut Running,
    picture: &Picture,
) -> anyhow::Result<()> {
    let (width, height) = (running.coded.0 as usize, running.coded.1 as usize);
    let size = image.data_size as usize;
    let (luma_offset, luma_pitch) = (image.offsets[0] as usize, image.pitches[0] as usize);
    let (chroma_offset, chroma_pitch) = (image.offsets[1] as usize, image.pitches[1] as usize);
    let fits = |offset: usize, pitch: usize, rows: usize| {
        pitch >= width && offset + pitch * (rows - 1) + width <= size
    };
    if (usize::from(image.width), usize::from(image.height)) < (width, height)
        || !fits(luma_offset, luma_pitch, height)
        || !fits(chroma_offset, chroma_pitch, height / 2)
    {
        bail!("the VA-API driver's NV12 image does not fit the picture");
    }
    let library = display.library;
    let mut mapped = ptr::null_mut();
    // SAFETY: the image's buffer is this display's; `mapped` is an out
    // value.
    let status = unsafe { (library.map_buffer)(display.display, image.buf, &mut mapped) };
    display.check(status, "vaMapBuffer")?;
    if mapped.is_null() {
        bail!("vaMapBuffer gave no memory");
    }
    // SAFETY: a mapped image's buffer holds `data_size` bytes, writable
    // until it is unmapped below.
    let data = unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), size) };
    let (picture_width, picture_height) = (picture.width, picture.height);
    for row in 0..height {
        let source = &picture.y[row.min(picture_height - 1) * picture_width..][..picture_width];
        let target = &mut data[luma_offset + row * luma_pitch..][..width];
        target[..picture_width].copy_from_slice(source);
        target[picture_width..].fill(source[picture_width - 1]);
    }
    let (chroma_width, chroma_height) = (picture_width / 2, picture_height / 2);
    let interleaved = &mut running.chroma_row[..width];
    for row in 0..height / 2 {
        let start = row.min(chroma_height - 1) * chroma_width;
        let (u, v) = (
            &picture.u[start..][..chroma_width],
            &picture.v[start..][..chroma_width],
        );
        for (column, pair) in interleaved.chunks_exact_mut(2).enumerate() {
            let column = column.min(chroma_width - 1);
            pair[0] = u[column];
            pair[1] = v[column];
        }
        // A whole row at once: mapped memory may be write-combined.
        data[chroma_offset + row * chroma_pitch..][..width].copy_from_slice(interleaved);
    }
    // SAFETY: the buffer was mapped above.
    let status = unsafe { (library.unmap_buffer)(display.display, image.buf) };
    display.check(status, "vaUnmapBuffer")
}

/// Copies what the driver encoded into `output`.
fn read_output(
    display: &Display,
    buffer: sys::VABufferID,
    output: &mut Vec<u8>,
) -> anyhow::Result<()> {
    let library = display.library;
    let mut mapped = ptr::null_mut();
    // SAFETY: the buffer is this display's output buffer, whose picture
    // has been synced.
    let status = unsafe { (library.map_buffer)(display.display, buffer, &mut mapped) };
    display.check(status, "vaMapBuffer")?;
    output.clear();
    let mut segment = mapped.cast::<sys::VACodedBufferSegment>().cast_const();
    let mut misaligned = false;
    while !segment.is_null() {
        // SAFETY: a mapped output buffer is a list of segments, each valid
        // until the buffer is unmapped.
        let current = unsafe { &*segment };
        misaligned |= current.bit_offset != 0;
        if !current.buf.is_null() && current.size > 0 {
            // SAFETY: a segment's data holds `size` bytes.
            output.extend_from_slice(unsafe {
                std::slice::from_raw_parts(current.buf.cast::<u8>(), current.size as usize)
            });
        }
        segment = current
            .next
            .cast::<sys::VACodedBufferSegment>()
            .cast_const();
    }
    // SAFETY: the buffer was mapped above.
    let status = unsafe { (library.unmap_buffer)(display.display, buffer) };
    display.check(status, "vaUnmapBuffer")?;
    if misaligned {
        bail!("the VA-API driver's output does not start at a byte");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_h265_tools_the_driver_offers() {
        // No features and no block sizes: the defaults, aligned to 16.
        assert_eq!(hevc_tools(None, None), (HevcTools::default(), 16));
        // Intel's low-power encoder, as its driver reports it: no AMP, SAO
        // and temporal prediction supported, quantizer changes required,
        // 16 to 64 sample coding blocks and 4 to 32 sample transforms.
        let field = |index: u32, value: u32| value << (2 * index);
        let features = field(sys::hevc_feature::AMP, 0)
            | field(sys::hevc_feature::SAO, 1)
            | field(sys::hevc_feature::TEMPORAL_MVP, 1)
            | field(sys::hevc_feature::STRONG_INTRA_SMOOTHING, 0)
            | field(sys::hevc_feature::SIGN_DATA_HIDING, 1)
            | field(sys::hevc_feature::CONSTRAINED_INTRA_PRED, 2)
            | field(sys::hevc_feature::TRANSFORM_SKIP, 1)
            | field(sys::hevc_feature::CU_QP_DELTA, 2);
        let block_sizes = field(sys::hevc_block_size::LOG2_MAX_CTB_MINUS3, 3)
            | field(sys::hevc_block_size::LOG2_MIN_CB_MINUS3, 1)
            | field(sys::hevc_block_size::LOG2_MAX_TB_MINUS2, 3)
            | field(sys::hevc_block_size::LOG2_MIN_TB_MINUS2, 0)
            | field(sys::hevc_block_size::MAX_DEPTH_INTER, 2)
            | field(sys::hevc_block_size::MAX_DEPTH_INTRA, 1);
        let (tools, alignment) = hevc_tools(Some(features), Some(block_sizes));
        assert_eq!(alignment, 16);
        // Features without block sizes: the default blocks, and quantizer
        // changes down to the smallest.
        let (defaults, alignment) = hevc_tools(Some(features), None);
        assert_eq!(alignment, 16);
        assert_eq!(defaults.cu_qp_delta_depth, 2);
        assert!(!defaults.amp);
        assert_eq!(
            tools,
            HevcTools {
                amp: false,
                sao: true,
                temporal_mvp: true,
                strong_intra_smoothing: false,
                // Only when required.
                sign_data_hiding: false,
                constrained_intra_pred: true,
                transform_skip: true,
                cu_qp_delta: true,
                cu_qp_delta_depth: 2,
                log2_min_cb: 4,
                log2_max_ctb: 6,
                log2_min_tb: 2,
                log2_max_tb: 5,
                max_transform_depth_inter: 2,
                max_transform_depth_intra: 1,
            }
        );
    }

    #[test]
    fn counts_pictures_as_each_codec_does() {
        let h264 = Stream::H264(H264Stream::new(H264Profile::High, 64, 64, 30, 1_000_000));
        let hevc = Stream::Hevc(HevcStream::new(
            64,
            64,
            (16, 16),
            30,
            1_000_000,
            HevcTools::default(),
        ));
        assert_eq!(poc(&h264, 0), 0);
        assert_eq!(poc(&h264, 3), 6);
        assert_eq!(poc(&hevc, 3), 3);
        // frame_num wraps at 16 bits; the order count keeps counting.
        assert_eq!(h264_frame_num(65_535), 65_535);
        assert_eq!(h264_frame_num(65_536), 0);
        assert_eq!(poc(&h264, 65_536), 131_072);
        // Past what a signed count holds, it wraps to zero, not below.
        assert!(poc(&hevc, u32::MAX) >= 0);
    }

    /// Layers of an export: each `(format, [(object, offset, pitch)])`.
    type Layers<'a> = &'a [(u32, &'a [(u32, u32, u32)])];

    /// A descriptor as a driver exports an NV12 surface of `width` by
    /// `height` in `layers`, each `(format, [(object, offset, pitch)])`.
    fn descriptor(
        width: u32,
        height: u32,
        objects: &[u64],
        layers: Layers<'_>,
    ) -> sys::VADRMPRIMESurfaceDescriptor {
        let mut descriptor = sys::VADRMPRIMESurfaceDescriptor {
            fourcc: sys::VA_FOURCC_NV12,
            width,
            height,
            num_objects: objects.len() as u32,
            num_layers: layers.len() as u32,
            ..Default::default()
        };
        for (index, &modifier) in objects.iter().enumerate() {
            descriptor.objects[index] = sys::VADRMPRIMEObject {
                fd: 10 + index as i32,
                size: 1 << 22,
                drm_format_modifier: modifier,
            };
        }
        for (index, &(format, planes)) in layers.iter().enumerate() {
            let layer = &mut descriptor.layers[index];
            layer.drm_format = format;
            layer.num_planes = planes.len() as u32;
            for (plane, &(object, offset, pitch)) in planes.iter().enumerate() {
                layer.object_index[plane] = object;
                layer.offset[plane] = offset;
                layer.pitch[plane] = pitch;
            }
        }
        descriptor
    }

    #[test]
    fn exported_layers_map_to_luma_and_chroma_planes() {
        const Y_TILED: u64 = 0x0100_0000_0000_0002;
        // Intel's and AMD's separate layers: luma, then chroma after it in
        // the same object, the chroma half the size, rounded up.
        let separate = descriptor(
            1921,
            1081,
            &[Y_TILED],
            &[
                (DRM_FORMAT_R8, &[(0, 0, 2048)]),
                (DRM_FORMAT_GR88, &[(0, 2048 * 1088, 2048)]),
            ],
        );
        let [luma, chroma] = nv12_layers(&separate).unwrap();
        assert_eq!(
            luma,
            Layer {
                fourcc: DRM_FORMAT_R8,
                width: 1921,
                height: 1081,
                modifier: Y_TILED,
                planes: vec![LayerPlane {
                    object: 0,
                    offset: 0,
                    pitch: 2048
                }],
            }
        );
        assert_eq!(
            (chroma.fourcc, chroma.width, chroma.height),
            (DRM_FORMAT_GR88, 961, 541)
        );
        assert_eq!(chroma.planes[0].offset, 2048 * 1088);
        // A compressed layout's metadata stays with its layer, each plane
        // in its own object with that object's modifier.
        const CCS: u64 = 0x0100_0000_0000_0006;
        let compressed = descriptor(
            64,
            64,
            &[CCS, CCS],
            &[
                (DRM_FORMAT_R8, &[(0, 0, 128), (1, 0, 64)]),
                (DRM_FORMAT_GR88, &[(0, 8192, 128), (1, 4096, 64)]),
            ],
        );
        let [luma, chroma] = nv12_layers(&compressed).unwrap();
        assert_eq!(luma.planes.len(), 2);
        assert_eq!(chroma.planes[1].object, 1);
        assert_eq!(chroma.modifier, CCS);
        // A driver that composed the layers anyway: its two planes split.
        let composed = descriptor(
            64,
            64,
            &[0],
            &[(DRM_FORMAT_NV12, &[(0, 0, 64), (0, 4096, 64)])],
        );
        let [luma, chroma] = nv12_layers(&composed).unwrap();
        assert_eq!((luma.fourcc, luma.planes[0].offset), (DRM_FORMAT_R8, 0));
        assert_eq!(
            (chroma.fourcc, chroma.width, chroma.planes[0].offset),
            (DRM_FORMAT_GR88, 32, 4096)
        );
    }

    #[test]
    fn exports_other_than_nv12_luma_and_chroma_are_refused() {
        let layers: Layers<'_> = &[
            (DRM_FORMAT_R8, &[(0, 0, 64)]),
            (DRM_FORMAT_GR88, &[(0, 4096, 64)]),
        ];
        // P010, as a 10-bit surface would be.
        let mut other = descriptor(64, 64, &[0], layers);
        other.fourcc = 0x3031_3050;
        assert!(nv12_layers(&other).is_err());
        // Layers in the wrong order, or a plane in an object not exported.
        let swapped = descriptor(
            64,
            64,
            &[0],
            &[
                (DRM_FORMAT_GR88, &[(0, 4096, 64)]),
                (DRM_FORMAT_R8, &[(0, 0, 64)]),
            ],
        );
        assert!(nv12_layers(&swapped).is_err());
        let missing = descriptor(
            64,
            64,
            &[0],
            &[
                (DRM_FORMAT_R8, &[(0, 0, 64)]),
                (DRM_FORMAT_GR88, &[(1, 0, 64)]),
            ],
        );
        assert!(nv12_layers(&missing).is_err());
        // No objects, or a layer with no planes.
        assert!(nv12_layers(&descriptor(64, 64, &[], layers)).is_err());
        let empty = descriptor(
            64,
            64,
            &[0],
            &[(DRM_FORMAT_R8, &[]), (DRM_FORMAT_GR88, &[(0, 4096, 64)])],
        );
        assert!(nv12_layers(&empty).is_err());
        // A composed layer needs both its planes.
        let half = descriptor(64, 64, &[0], &[(DRM_FORMAT_NV12, &[(0, 0, 64)])]);
        assert!(nv12_layers(&half).is_err());
    }

    #[test]
    fn a_surface_reads_back_into_the_pictures_planes() {
        // A 4x2 picture in a surface coded at 8x4, pitch 16, its chroma
        // after the luma's four rows.
        let (pitch, chroma_offset) = (16, 64);
        let mut data = vec![0xee_u8; chroma_offset + pitch * 2];
        for row in 0..2 {
            for column in 0..4 {
                data[row * pitch + column] = (10 * row + column) as u8;
            }
        }
        // One row of chroma: two blue and red differences, interleaved.
        data[chroma_offset..chroma_offset + 4].copy_from_slice(&[100, 200, 101, 201]);
        let mut picture = Picture::default();
        split_nv12(
            &data,
            [(0, pitch), (chroma_offset, pitch)],
            (4, 2),
            &mut picture,
        )
        .unwrap();
        assert_eq!((picture.width, picture.height), (4, 2));
        assert_eq!(picture.chroma, ChromaMode::Yuv420);
        assert_eq!(picture.y, [0, 1, 2, 3, 10, 11, 12, 13]);
        assert_eq!(picture.u, [100, 101]);
        assert_eq!(picture.v, [200, 201]);
        // An image too small for the picture is refused, not read past.
        assert!(
            split_nv12(
                &data[..66],
                [(0, pitch), (chroma_offset, pitch)],
                (4, 2),
                &mut picture
            )
            .is_err()
        );
        assert!(
            split_nv12(
                &data,
                [(0, 2), (chroma_offset, pitch)],
                (4, 2),
                &mut picture
            )
            .is_err()
        );
    }
}
