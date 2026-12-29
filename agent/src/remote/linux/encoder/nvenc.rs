//! Hardware encoding on NVIDIA GPUs with NVENC, through the driver's
//! `libnvidia-encode.so.1` and `libcuda.so.1`, which are loaded when first
//! needed so the Agent runs, and encodes in software, on computers without
//! them.
//!
//! The encoder runs in the first GPU's primary CUDA context, configured as
//! the Windows encoder is: constant bitrate with a single-frame buffer, the
//! ultra-low-latency tuning, no B-frames, and keyframes only on request,
//! each with the parameter sets before it. A picture converted on the CPU
//! is copied into an input buffer NVENC allocates, which the driver
//! uploads. A picture converted on the GPU (`gl`) is copied by CUDA from
//! the converter's textures into device memory ([`DevicePicture`]), which
//! NVENC reads in place: the frame never leaves the GPU.
mod sys;

use std::ffi::{CStr, c_int, c_uint, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, bail};
use meshrmm_protocol::{ChromaMode, Codec};

use super::gl::Planes;
use super::{Limits, Picture};

/// The libraries, loaded once; they stay loaded for the life of the process.
struct Library {
    api: sys::NV_ENCODE_API_FUNCTION_LIST,
    cuda: Cuda,
    _encode: libloading::Library,
    _cuda: libloading::Library,
}

// SAFETY: the function list is read-only after loading, and NVENC and CUDA
// may be called from any thread.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

struct Cuda {
    device_get_count: sys::CuDeviceGetCount,
    device_get: sys::CuDeviceGet,
    primary_ctx_retain: sys::CuDevicePrimaryCtxRetain,
    ctx_push_current: sys::CuCtxPushCurrent,
    ctx_pop_current: sys::CuCtxPopCurrent,
    mem_alloc_pitch: sys::CuMemAllocPitch,
    mem_free: sys::CuMemFree,
    memcpy_2d: sys::CuMemcpy2D,
    graphics_gl_register_image: sys::CuGraphicsGlRegisterImage,
    graphics_unregister_resource: sys::CuGraphicsUnregisterResource,
    graphics_map_resources: sys::CuGraphicsMapResources,
    graphics_unmap_resources: sys::CuGraphicsMapResources,
    graphics_sub_resource_get_mapped_array: sys::CuGraphicsSubResourceGetMappedArray,
}

/// What the NVIDIA driver offers, or why it can't be used.
fn library() -> Result<&'static Library, &'static str> {
    static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| load().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(String::as_str)
}

fn load() -> anyhow::Result<Library> {
    // SAFETY: loading NVIDIA's driver libraries runs no code beyond their
    // initializers, which are safe to run in any process.
    let cuda_library = unsafe { libloading::Library::new("libcuda.so.1") }
        .context("the NVIDIA CUDA driver (libcuda.so.1) is not installed")?;
    // SAFETY: as above.
    let encode = unsafe { libloading::Library::new("libnvidia-encode.so.1") }
        .context("the NVIDIA encoder library (libnvidia-encode.so.1) is not installed")?;
    // SAFETY: each symbol is looked up with the C signature the CUDA driver
    // API and nvEncodeAPI.h give it.
    unsafe {
        let init: sys::CuInit = *cuda_library.get(b"cuInit\0")?;
        let cuda = Cuda {
            device_get_count: *cuda_library.get(b"cuDeviceGetCount\0")?,
            device_get: *cuda_library.get(b"cuDeviceGet\0")?,
            primary_ctx_retain: *cuda_library.get(b"cuDevicePrimaryCtxRetain\0")?,
            ctx_push_current: *cuda_library.get(b"cuCtxPushCurrent_v2\0")?,
            ctx_pop_current: *cuda_library.get(b"cuCtxPopCurrent_v2\0")?,
            mem_alloc_pitch: *cuda_library.get(b"cuMemAllocPitch_v2\0")?,
            mem_free: *cuda_library.get(b"cuMemFree_v2\0")?,
            memcpy_2d: *cuda_library.get(b"cuMemcpy2D_v2\0")?,
            graphics_gl_register_image: *cuda_library.get(b"cuGraphicsGLRegisterImage\0")?,
            graphics_unregister_resource: *cuda_library.get(b"cuGraphicsUnregisterResource\0")?,
            graphics_map_resources: *cuda_library.get(b"cuGraphicsMapResources\0")?,
            graphics_unmap_resources: *cuda_library.get(b"cuGraphicsUnmapResources\0")?,
            graphics_sub_resource_get_mapped_array: *cuda_library
                .get(b"cuGraphicsSubResourceGetMappedArray\0")?,
        };
        let result = init(0);
        if result != sys::CUDA_SUCCESS {
            bail!("CUDA did not start (error {result})");
        }
        let max_version: sys::NvEncodeApiGetMaxSupportedVersion =
            *encode.get(b"NvEncodeAPIGetMaxSupportedVersion\0")?;
        let mut version = 0;
        check(
            max_version(&mut version),
            "NvEncodeAPIGetMaxSupportedVersion",
        )?;
        let needed = (sys::NVENCAPI_MAJOR_VERSION << 4) | sys::NVENCAPI_MINOR_VERSION;
        if version < needed {
            bail!(
                "the NVIDIA driver offers NVENC {}.{}; 12.0 or later is needed",
                version >> 4,
                version & 0xf
            );
        }
        let create: sys::NvEncodeApiCreateInstance = *encode.get(b"NvEncodeAPICreateInstance\0")?;
        let mut api: sys::NV_ENCODE_API_FUNCTION_LIST = sys::zeroed();
        api.version = sys::NV_ENCODE_API_FUNCTION_LIST_VER;
        check(create(&mut api), "NvEncodeAPICreateInstance")?;
        Ok(Library {
            api,
            cuda,
            _encode: encode,
            _cuda: cuda_library,
        })
    }
}

/// Fails with `call`'s name when NVENC returned an error.
fn check(status: sys::NvEncStatus, call: &str) -> anyhow::Result<()> {
    if status == sys::NV_ENC_SUCCESS {
        Ok(())
    } else {
        bail!("{call} failed with NVENC error {status}")
    }
}

/// A function NVENC's function list must have.
fn function<T>(function: Option<T>, name: &str) -> anyhow::Result<T> {
    function.with_context(|| format!("the NVIDIA driver has no {name}"))
}

/// An NVENC session on the shared CUDA context, opened and checked for the
/// codec and chroma, and initialized once the picture size is known.
pub(super) struct Session {
    library: &'static Library,
    encoder: sys::Encoder,
    codec: Codec,
    chroma: ChromaMode,
    limits: Limits,
    live_bitrate: bool,
    /// Boxed: the initialization parameters are large.
    running: Option<Box<Running>>,
    /// Whether the session counts as a user of the first session
    /// ([`FirstSession`]), which it lets go of once destroyed.
    after_first: bool,
}

// SAFETY: the session and its context are used by one thread at a time,
// which NVENC and CUDA allow from any thread.
unsafe impl Send for Session {}

/// What an initialized session encodes with.
struct Running {
    width: u32,
    height: u32,
    initialize: sys::NV_ENC_INITIALIZE_PARAMS,
    /// What `initialize.encode_config` points at; boxed so it never moves.
    config: Box<sys::NV_ENC_CONFIG>,
    input: *mut c_void,
    bitstream: *mut c_void,
    frame: u32,
    /// Device pictures registered as input, by address and pitch.
    registered: Vec<((sys::CuDevicePtr, usize), *mut c_void)>,
}

/// The most device pictures kept registered; the encoder cycles through
/// three.
const MAX_REGISTERED: usize = 4;

impl Session {
    /// Opens a session for `codec` and `chroma` on the first GPU. Fails
    /// when there is no NVIDIA driver, no GPU or no encoder for them.
    pub(super) fn open(codec: Codec, chroma: ChromaMode) -> anyhow::Result<Self> {
        FirstSession::enter()?;
        match Self::open_alone(codec, chroma) {
            Ok(mut session) => {
                session.after_first = true;
                Ok(session)
            }
            Err(error) => {
                FirstSession::leave();
                Err(error)
            }
        }
    }

    /// [`open`](Self::open), without opening [`FirstSession`] or counting
    /// the session as one of its users.
    fn open_alone(codec: Codec, chroma: ChromaMode) -> anyhow::Result<Self> {
        let library = library().map_err(|error| anyhow::anyhow!("{error}"))?;
        let context = create_context(library)?;
        let mut session = Self {
            library,
            encoder: ptr::null_mut(),
            codec,
            chroma,
            limits: Limits {
                max: (0, 0),
                min: (0, 0),
            },
            live_bitrate: false,
            running: None,
            after_first: false,
        };
        let mut parameters: sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = sys::zeroed();
        parameters.version = sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        parameters.device_type = sys::NV_ENC_DEVICE_TYPE_CUDA;
        parameters.device = context;
        parameters.api_version = sys::NVENCAPI_VERSION;
        let open = function(
            library.api.open_encode_session_ex,
            "nvEncOpenEncodeSessionEx",
        )?;
        // SAFETY: the parameters are initialized as the SDK asks, and the
        // context lives for the life of the process.
        let status = unsafe { open(&mut parameters, &mut session.encoder) };
        if status != sys::NV_ENC_SUCCESS {
            // A failed open leaves nothing to destroy.
            session.encoder = ptr::null_mut();
            bail!(
                "the GPU could not start an NVENC session (NVENC error {status}; consumer GPUs allow a few at a time)"
            );
        }
        session.check_support()?;
        Ok(session)
    }

    fn codec_guid(&self) -> sys::Guid {
        match self.codec {
            Codec::H264 => sys::NV_ENC_CODEC_H264_GUID,
            Codec::H265 => sys::NV_ENC_CODEC_HEVC_GUID,
        }
    }

    /// Checks the GPU encodes the codec and chroma, and reads its limits.
    fn check_support(&mut self) -> anyhow::Result<()> {
        let api = &self.library.api;
        let count_guids = function(api.get_encode_guid_count, "nvEncGetEncodeGUIDCount")?;
        let get_guids = function(api.get_encode_guids, "nvEncGetEncodeGUIDs")?;
        let mut count = 0;
        // SAFETY: the session is open and `count` is a valid out pointer.
        check(
            unsafe { count_guids(self.encoder, &mut count) },
            "nvEncGetEncodeGUIDCount",
        )?;
        let mut guids = vec![
            sys::Guid {
                data1: 0,
                data2: 0,
                data3: 0,
                data4: [0; 8],
            };
            count as usize
        ];
        // SAFETY: `guids` holds `count` GUIDs.
        check(
            unsafe { get_guids(self.encoder, guids.as_mut_ptr(), count, &mut count) },
            "nvEncGetEncodeGUIDs",
        )?;
        guids.truncate(count as usize);
        if !guids.contains(&self.codec_guid()) {
            bail!("this NVIDIA GPU has no {:?} encoder", self.codec);
        }
        if self.chroma == ChromaMode::Yuv444
            && self.capability(sys::NV_ENC_CAPS_SUPPORT_YUV444_ENCODE)? == 0
        {
            bail!("this NVIDIA GPU has no 4:4:4 {:?} encoder", self.codec);
        }
        let max = (
            self.capability(sys::NV_ENC_CAPS_WIDTH_MAX)?,
            self.capability(sys::NV_ENC_CAPS_HEIGHT_MAX)?,
        );
        // Drivers before the minimum was reported answer with an error.
        let min = (
            self.capability(sys::NV_ENC_CAPS_WIDTH_MIN).unwrap_or(0),
            self.capability(sys::NV_ENC_CAPS_HEIGHT_MIN).unwrap_or(0),
        );
        if max.0 < 2 || max.1 < 2 {
            bail!("NVENC reported no picture size it encodes");
        }
        self.limits = Limits {
            max: (max.0 as u32, max.1 as u32),
            min: (min.0.max(2) as u32, min.1.max(2) as u32),
        };
        self.live_bitrate = self.capability(sys::NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE)? != 0;
        Ok(())
    }

    fn capability(&self, capability: u32) -> anyhow::Result<c_int> {
        let get_caps = function(self.library.api.get_encode_caps, "nvEncGetEncodeCaps")?;
        let mut parameters: sys::NV_ENC_CAPS_PARAM = sys::zeroed();
        parameters.version = sys::NV_ENC_CAPS_PARAM_VER;
        parameters.caps_to_query = capability;
        let mut value = 0;
        // SAFETY: the session is open, and both pointers are valid.
        check(
            unsafe { get_caps(self.encoder, self.codec_guid(), &mut parameters, &mut value) },
            "nvEncGetEncodeCaps",
        )?;
        Ok(value)
    }

    pub(super) fn limits(&self) -> Limits {
        self.limits
    }

    /// NVENC's own description of the last error, after `call` failed.
    fn error(&self, call: &str, status: sys::NvEncStatus) -> anyhow::Error {
        let detail = self
            .library
            .api
            .get_last_error_string
            .map(|last_error| {
                // SAFETY: the session is open; NVENC returns a string it
                // keeps, or null.
                let text = unsafe { last_error(self.encoder) };
                if text.is_null() {
                    String::new()
                } else {
                    // SAFETY: a non-null result is a NUL-terminated string.
                    unsafe { CStr::from_ptr(text) }
                        .to_string_lossy()
                        .into_owned()
                }
            })
            .unwrap_or_default();
        if detail.is_empty() {
            anyhow::anyhow!("{call} failed with NVENC error {status}")
        } else {
            anyhow::anyhow!("{call} failed with NVENC error {status}: {detail}")
        }
    }

    fn call(&self, status: sys::NvEncStatus, call: &str) -> anyhow::Result<()> {
        if status == sys::NV_ENC_SUCCESS {
            Ok(())
        } else {
            Err(self.error(call, status))
        }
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
            bail!("the NVENC session already encodes another size");
        }
        let Limits { max, min } = self.limits;
        if width > max.0 || height > max.1 || width < min.0 || height < min.1 {
            bail!(
                "NVENC encodes {:?} pictures from {}x{} to {}x{}, not {width}x{height}",
                self.codec,
                min.0,
                min.1,
                max.0,
                max.1
            );
        }
        let api = &self.library.api;
        let preset_config = function(
            api.get_encode_preset_config_ex,
            "nvEncGetEncodePresetConfigEx",
        )?;
        let initialize = function(api.initialize_encoder, "nvEncInitializeEncoder")?;
        let mut preset: Box<sys::NV_ENC_PRESET_CONFIG> = Box::new(sys::zeroed());
        preset.version = sys::NV_ENC_PRESET_CONFIG_VER;
        preset.preset_cfg.version = sys::NV_ENC_CONFIG_VER;
        // SAFETY: the session is open and the preset is initialized.
        let status = unsafe {
            preset_config(
                self.encoder,
                self.codec_guid(),
                PRESET,
                sys::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                &mut *preset,
            )
        };
        self.call(status, "nvEncGetEncodePresetConfigEx")?;
        let mut config = Box::new(preset.preset_cfg);
        configure(
            &mut config,
            self.codec,
            self.chroma,
            frames_per_second,
            bits_per_second,
        );
        let mut parameters: sys::NV_ENC_INITIALIZE_PARAMS = sys::zeroed();
        parameters.version = sys::NV_ENC_INITIALIZE_PARAMS_VER;
        parameters.encode_guid = self.codec_guid();
        parameters.preset_guid = PRESET;
        parameters.encode_width = width;
        parameters.encode_height = height;
        parameters.dar_width = width;
        parameters.dar_height = height;
        parameters.frame_rate_num = frames_per_second.max(1);
        parameters.frame_rate_den = 1;
        parameters.enable_ptd = 1;
        parameters.encode_config = &mut *config;
        parameters.max_encode_width = width;
        parameters.max_encode_height = height;
        parameters.tuning_info = sys::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        parameters.buffer_format = self.buffer_format();
        // SAFETY: the parameters and the configuration they point at are
        // initialized, and the session is open.
        let status = unsafe { initialize(self.encoder, &mut parameters) };
        self.call(status, "nvEncInitializeEncoder")?;
        let mut running = Box::new(Running {
            width,
            height,
            initialize: parameters,
            config,
            input: ptr::null_mut(),
            bitstream: ptr::null_mut(),
            frame: 0,
            registered: Vec::new(),
        });
        let created = self.create_buffers(&mut running);
        // Buffers already created are destroyed with the session.
        self.running = Some(running);
        created
    }

    fn buffer_format(&self) -> u32 {
        match self.chroma {
            ChromaMode::Yuv420 => sys::NV_ENC_BUFFER_FORMAT_IYUV,
            ChromaMode::Yuv444 => sys::NV_ENC_BUFFER_FORMAT_YUV444,
        }
    }

    fn create_buffers(&self, running: &mut Running) -> anyhow::Result<()> {
        let api = &self.library.api;
        let create_input = function(api.create_input_buffer, "nvEncCreateInputBuffer")?;
        let create_bitstream = function(api.create_bitstream_buffer, "nvEncCreateBitstreamBuffer")?;
        let mut input: sys::NV_ENC_CREATE_INPUT_BUFFER = sys::zeroed();
        input.version = sys::NV_ENC_CREATE_INPUT_BUFFER_VER;
        input.width = running.width;
        input.height = running.height;
        input.buffer_fmt = self.buffer_format();
        // SAFETY: the encoder is initialized and the parameters are valid.
        let status = unsafe { create_input(self.encoder, &mut input) };
        self.call(status, "nvEncCreateInputBuffer")?;
        running.input = input.input_buffer;
        let mut bitstream: sys::NV_ENC_CREATE_BITSTREAM_BUFFER = sys::zeroed();
        bitstream.version = sys::NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
        // SAFETY: as above.
        let status = unsafe { create_bitstream(self.encoder, &mut bitstream) };
        self.call(status, "nvEncCreateBitstreamBuffer")?;
        running.bitstream = bitstream.bitstream_buffer;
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
        let Some(running) = &self.running else {
            bail!("the NVENC session was not initialized");
        };
        if (picture.width as u32, picture.height as u32) != (running.width, running.height) {
            bail!("the picture is not the size the NVENC session encodes");
        }
        let (input, buffer_fmt, mapped) = match picture.cuda() {
            Some(device) => {
                let (input, format) = self.map(device)?;
                (input, format, Some(input))
            }
            None => {
                self.upload(picture, running.input, running.height)?;
                (running.input, self.buffer_format(), None)
            }
        };
        let encoded = self.encode_input(input, buffer_fmt, keyframe, output);
        if let Some(mapped) = mapped
            && let Some(unmap) = self.library.api.unmap_input_resource
        {
            // SAFETY: the resource was mapped for this picture, which
            // NVENC has finished reading once its bitstream was locked.
            unsafe { unmap(self.encoder, mapped) };
        }
        encoded
    }

    /// The device picture as NVENC input, registered unless it already is,
    /// and mapped; unmap it once encoded.
    fn map(&mut self, device: &DevicePicture) -> anyhow::Result<(*mut c_void, u32)> {
        let api = &self.library.api;
        let register = function(api.register_resource, "nvEncRegisterResource")?;
        let map = function(api.map_input_resource, "nvEncMapInputResource")?;
        let format = match device.chroma {
            ChromaMode::Yuv420 => sys::NV_ENC_BUFFER_FORMAT_NV12,
            ChromaMode::Yuv444 => sys::NV_ENC_BUFFER_FORMAT_YUV444,
        };
        let key = (device.pointer, device.pitch);
        let running = self.running.as_mut().expect("the session is initialized");
        let registered = match running.registered.iter().find(|(known, _)| *known == key) {
            Some(&(_, registered)) => registered,
            None => {
                if running.registered.len() >= MAX_REGISTERED {
                    let (_, oldest) = running.registered.remove(0);
                    if let Some(unregister) = api.unregister_resource {
                        // SAFETY: the resource was registered with this
                        // session and is not mapped.
                        unsafe { unregister(self.encoder, oldest) };
                    }
                }
                let mut parameters: sys::NV_ENC_REGISTER_RESOURCE = sys::zeroed();
                parameters.version = sys::NV_ENC_REGISTER_RESOURCE_VER;
                parameters.resource_type = sys::NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
                parameters.width = device.width;
                parameters.height = device.height;
                parameters.pitch = device.pitch as u32;
                parameters.resource_to_register = device.pointer as *mut c_void;
                parameters.buffer_format = format;
                parameters.buffer_usage = sys::NV_ENC_INPUT_IMAGE;
                // SAFETY: the device memory holds the picture at this pitch
                // in the session's context.
                let status = unsafe { register(self.encoder, &mut parameters) };
                if status != sys::NV_ENC_SUCCESS {
                    return Err(self.error("nvEncRegisterResource", status));
                }
                let running = self.running.as_mut().expect("the session is initialized");
                running
                    .registered
                    .push((key, parameters.registered_resource));
                parameters.registered_resource
            }
        };
        let mut parameters: sys::NV_ENC_MAP_INPUT_RESOURCE = sys::zeroed();
        parameters.version = sys::NV_ENC_MAP_INPUT_RESOURCE_VER;
        parameters.registered_resource = registered;
        // SAFETY: the resource is registered with this session.
        let status = unsafe { map(self.encoder, &mut parameters) };
        self.call(status, "nvEncMapInputResource")?;
        Ok((parameters.mapped_resource, parameters.mapped_buffer_fmt))
    }

    /// Encodes `input`, in `buffer_fmt`, into `output`.
    fn encode_input(
        &mut self,
        input: *mut c_void,
        buffer_fmt: u32,
        keyframe: bool,
        output: &mut Vec<u8>,
    ) -> anyhow::Result<bool> {
        let api = &self.library.api;
        let encode = function(api.encode_picture, "nvEncEncodePicture")?;
        let lock = function(api.lock_bitstream, "nvEncLockBitstream")?;
        let unlock = function(api.unlock_bitstream, "nvEncUnlockBitstream")?;
        let running = self.running.as_mut().expect("the session is initialized");
        let mut parameters: sys::NV_ENC_PIC_PARAMS = sys::zeroed();
        parameters.version = sys::NV_ENC_PIC_PARAMS_VER;
        parameters.input_width = running.width;
        parameters.input_height = running.height;
        parameters.input_pitch = 0;
        parameters.frame_idx = running.frame;
        parameters.input_time_stamp = u64::from(running.frame);
        parameters.input_buffer = input;
        parameters.output_bitstream = running.bitstream;
        parameters.buffer_fmt = buffer_fmt;
        parameters.picture_struct = sys::NV_ENC_PIC_STRUCT_FRAME;
        if keyframe {
            parameters.encode_pic_flags =
                sys::NV_ENC_PIC_FLAG_FORCEIDR | sys::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        running.frame = running.frame.wrapping_add(1);
        let bitstream_buffer = running.bitstream;
        // SAFETY: the buffers belong to this initialized session, and the
        // input is unlocked after the picture was copied in, or mapped.
        let status = unsafe { encode(self.encoder, &mut parameters) };
        self.call(status, "nvEncEncodePicture")?;
        let mut locked: sys::NV_ENC_LOCK_BITSTREAM = sys::zeroed();
        locked.version = sys::NV_ENC_LOCK_BITSTREAM_VER;
        locked.output_bitstream = bitstream_buffer;
        // SAFETY: as above. Without `doNotWait` this waits for the picture.
        let status = unsafe { lock(self.encoder, &mut locked) };
        self.call(status, "nvEncLockBitstream")?;
        output.clear();
        if !locked.bitstream_buffer_ptr.is_null() {
            // SAFETY: while locked, the buffer holds this many bytes.
            output.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    locked.bitstream_buffer_ptr.cast::<u8>(),
                    locked.bitstream_size_in_bytes as usize,
                )
            });
        }
        // SAFETY: the bitstream was locked above.
        let status = unsafe { unlock(self.encoder, bitstream_buffer) };
        self.call(status, "nvEncUnlockBitstream")?;
        Ok(matches!(
            locked.picture_type,
            sys::NV_ENC_PIC_TYPE_IDR | sys::NV_ENC_PIC_TYPE_I
        ))
    }

    /// Copies `picture`'s planes into the input buffer, laid out as NVENC
    /// reads its planar formats: each plane after the one before, chroma
    /// rows half the luma pitch in 4:2:0.
    fn upload(&self, picture: &Picture, input: *mut c_void, height: u32) -> anyhow::Result<()> {
        let api = &self.library.api;
        let lock = function(api.lock_input_buffer, "nvEncLockInputBuffer")?;
        let unlock = function(api.unlock_input_buffer, "nvEncUnlockInputBuffer")?;
        let mut locked: sys::NV_ENC_LOCK_INPUT_BUFFER = sys::zeroed();
        locked.version = sys::NV_ENC_LOCK_INPUT_BUFFER_VER;
        locked.input_buffer = input;
        // SAFETY: the input buffer belongs to this session.
        let status = unsafe { lock(self.encoder, &mut locked) };
        self.call(status, "nvEncLockInputBuffer")?;
        let pitch = locked.pitch as usize;
        let height = height as usize;
        let (chroma_pitch, chroma_width, chroma_height) = match self.chroma {
            ChromaMode::Yuv420 => (pitch.div_ceil(2), picture.width / 2, height.div_ceil(2)),
            ChromaMode::Yuv444 => (pitch, picture.width, height),
        };
        let size = pitch * height + 2 * chroma_pitch * chroma_height;
        let fits = pitch >= picture.width && !locked.buffer_data_ptr.is_null();
        if fits {
            // SAFETY: a locked input buffer of this format holds the luma
            // plane and both chroma planes at these pitches.
            let buffer = unsafe {
                std::slice::from_raw_parts_mut(locked.buffer_data_ptr.cast::<u8>(), size)
            };
            let (luma, chroma) = buffer.split_at_mut(pitch * height);
            let (u, v) = chroma.split_at_mut(chroma_pitch * chroma_height);
            copy_plane(luma, pitch, &picture.y, picture.width);
            copy_plane(u, chroma_pitch, &picture.u, chroma_width);
            copy_plane(v, chroma_pitch, &picture.v, chroma_width);
        }
        // SAFETY: the buffer was locked above.
        let status = unsafe { unlock(self.encoder, input) };
        self.call(status, "nvEncUnlockInputBuffer")?;
        if !fits {
            bail!("NVENC locked an input buffer narrower than the picture");
        }
        Ok(())
    }

    /// Changes the bitrate without a keyframe, where the GPU allows it.
    pub(super) fn set_bitrate(
        &mut self,
        frames_per_second: u32,
        bits_per_second: u32,
    ) -> anyhow::Result<()> {
        if !self.live_bitrate {
            bail!("this NVIDIA GPU cannot change the bitrate while encoding");
        }
        let Some(running) = self.running.as_mut() else {
            return Ok(());
        };
        set_rate(
            &mut running.config.rc_params,
            frames_per_second,
            bits_per_second,
        );
        let reconfigure = function(
            self.library.api.reconfigure_encoder,
            "nvEncReconfigureEncoder",
        )?;
        let mut parameters = sys::NV_ENC_RECONFIGURE_PARAMS {
            version: sys::NV_ENC_RECONFIGURE_PARAMS_VER,
            re_init_encode_params: running.initialize,
            // Neither reset nor a forced IDR.
            flags: 0,
        };
        parameters.re_init_encode_params.encode_config = &mut *running.config;
        // SAFETY: the parameters are the session's own, with the new rate.
        let status = unsafe { reconfigure(self.encoder, &mut parameters) };
        self.call(status, "nvEncReconfigureEncoder")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let api = &self.library.api;
        if !self.encoder.is_null() {
            if let Some(running) = self.running.take() {
                // The encoder is flushed before anything of it is freed, as
                // `nvEncDestroyEncoder`'s documentation asks.
                if let Some(encode) = api.encode_picture {
                    let mut end: sys::NV_ENC_PIC_PARAMS = sys::zeroed();
                    end.version = sys::NV_ENC_PIC_PARAMS_VER;
                    end.encode_pic_flags = sys::NV_ENC_PIC_FLAG_EOS;
                    // SAFETY: an end-of-stream picture carries no buffers;
                    // in synchronous mode the call returns once flushed.
                    unsafe { encode(self.encoder, &mut end) };
                }
                // SAFETY: the buffers and resources belong to this session
                // and are no longer locked or mapped.
                unsafe {
                    if let Some(unregister) = api.unregister_resource {
                        for (_, resource) in &running.registered {
                            unregister(self.encoder, *resource);
                        }
                    }
                    if let Some(destroy) = api.destroy_input_buffer
                        && !running.input.is_null()
                    {
                        destroy(self.encoder, running.input);
                    }
                    if let Some(destroy) = api.destroy_bitstream_buffer
                        && !running.bitstream.is_null()
                    {
                        destroy(self.encoder, running.bitstream);
                    }
                }
            }
            if let Some(destroy) = api.destroy_encoder {
                // SAFETY: the session is open and nothing uses it now.
                unsafe { destroy(self.encoder) };
            }
        }
        if self.after_first {
            FirstSession::leave();
        }
    }
}

/// The session opened before the process's other NVENC sessions and
/// destroyed after them: one of the smallest pictures, which encodes
/// nothing.
///
/// NVIDIA's driver keeps the first of the sessions open together in a
/// thread of its own, in `libnvcuvid`, after it is destroyed: destroying it
/// while another session is open crashes the process about a second later,
/// as when one viewer's stream stops while another's goes on (NVIDIA's bug
/// 6610402, in drivers from 520 to at least 620). Sessions destroyed in the
/// reverse of the order they opened are safe, so the first is one that
/// waits for all the others. It is not kept for the life of the process:
/// with a session open at exit, `libnvcuvid` can hang the process as it
/// ends.
struct FirstSession {
    session: Option<Session>,
    /// The sessions open after it.
    users: usize,
}

static FIRST_SESSION: Mutex<FirstSession> = Mutex::new(FirstSession {
    session: None,
    users: 0,
});

impl FirstSession {
    /// Counts a session about to open, opening the first session unless it
    /// is open.
    fn enter() -> anyhow::Result<()> {
        let mut first = FIRST_SESSION.lock().unwrap_or_else(|e| e.into_inner());
        if first.session.is_none() {
            let mut session = Session::open_alone(Codec::H264, ChromaMode::Yuv420)
                .context("could not open the first NVENC session")?;
            let (width, height) = session.limits().min;
            session
                .initialize(width.max(2), height.max(2), 30, 100_000)
                .context("could not start the first NVENC session")?;
            first.session = Some(session);
        }
        first.users += 1;
        Ok(())
    }

    /// Counts a session destroyed or never opened, destroying the first
    /// session after the last.
    fn leave() {
        let mut first = FIRST_SESSION.lock().unwrap_or_else(|e| e.into_inner());
        first.users = first.users.saturating_sub(1);
        if first.users == 0 {
            // Opened alone, it leaves nothing to count.
            drop(first.session.take());
        }
    }
}

/// Speed over compression, as on Windows and as Sunshine streams; NVENC's
/// third preset still encodes 4K at well over 60 frames a second on the
/// GPUs that have the encoder.
const PRESET: sys::Guid = sys::NV_ENC_PRESET_P3_GUID;

/// The first GPU's primary CUDA context, retained once for the life of the
/// process. NVENC sessions and the converter's copies share it, so device
/// memory one allocates the other reads.
fn create_context(library: &Library) -> anyhow::Result<sys::CuContext> {
    static CONTEXT: OnceLock<Result<usize, String>> = OnceLock::new();
    CONTEXT
        .get_or_init(|| {
            retain_primary_context(library)
                .map(|context| context as usize)
                .map_err(|error| format!("{error:#}"))
        })
        .clone()
        .map(|context| context as sys::CuContext)
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn retain_primary_context(library: &Library) -> anyhow::Result<sys::CuContext> {
    let cuda = &library.cuda;
    let mut count = 0;
    // SAFETY: CUDA was initialized when the library loaded; the out
    // pointers are valid.
    unsafe {
        if (cuda.device_get_count)(&mut count) != sys::CUDA_SUCCESS || count < 1 {
            bail!("CUDA found no NVIDIA GPU");
        }
        let mut device = 0;
        let result = (cuda.device_get)(&mut device, CUDA_DEVICE);
        if result != sys::CUDA_SUCCESS {
            bail!("CUDA could not open the GPU (error {result})");
        }
        let mut context = ptr::null_mut();
        let result = (cuda.primary_ctx_retain)(&mut context, device);
        if result != sys::CUDA_SUCCESS {
            bail!("CUDA could not create a context on the GPU (error {result})");
        }
        Ok(context)
    }
}

/// The CUDA device NVENC encodes on, which the converter must draw on too.
pub(super) const CUDA_DEVICE: c_int = 0;

/// The shared context made current on this thread, until dropped.
struct ContextGuard(&'static Library);

impl ContextGuard {
    fn push(library: &'static Library) -> anyhow::Result<Self> {
        let context = create_context(library)?;
        // SAFETY: the context is valid for the life of the process.
        let result = unsafe { (library.cuda.ctx_push_current)(context) };
        if result != sys::CUDA_SUCCESS {
            bail!("CUDA could not make its context current (error {result})");
        }
        Ok(Self(library))
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        let mut popped = ptr::null_mut();
        // SAFETY: the context was pushed on this thread.
        unsafe { (self.0.cuda.ctx_pop_current)(&mut popped) };
    }
}

fn cuda_check(result: sys::CuResult, call: &str) -> anyhow::Result<()> {
    if result == sys::CUDA_SUCCESS {
        Ok(())
    } else {
        bail!("{call} failed with CUDA error {result}")
    }
}

/// A picture in device memory, as NVENC reads it: NV12 in 4:2:0, three
/// planes in 4:4:4, each plane `pitch` bytes a row and the next starting
/// right after it.
pub(super) struct DevicePicture {
    library: &'static Library,
    pointer: sys::CuDevicePtr,
    pitch: usize,
    width: u32,
    height: u32,
    chroma: ChromaMode,
}

// SAFETY: device memory belongs to the context, not to a thread.
unsafe impl Send for DevicePicture {}

impl DevicePicture {
    /// Device memory for a `width` by `height` picture in `chroma`.
    pub(super) fn new(width: u32, height: u32, chroma: ChromaMode) -> anyhow::Result<Self> {
        let library = library().map_err(|error| anyhow::anyhow!("{error}"))?;
        let _context = ContextGuard::push(library)?;
        let mut pointer = 0;
        let mut pitch = 0;
        // SAFETY: the context is current and the out pointers are valid.
        let result = unsafe {
            (library.cuda.mem_alloc_pitch)(
                &mut pointer,
                &mut pitch,
                width as usize,
                rows(height, chroma),
                16,
            )
        };
        cuda_check(result, "cuMemAllocPitch")?;
        Ok(Self {
            library,
            pointer,
            pitch,
            width,
            height,
            chroma,
        })
    }

    pub(super) fn size(&self) -> (u32, u32, ChromaMode) {
        (self.width, self.height, self.chroma)
    }

    /// Copies the converter's drawn `planes` in. Called with the
    /// converter's context current, after it finished drawing.
    pub(super) fn copy_from(
        &mut self,
        copy: &mut GlCopy,
        planes: Planes<'_>,
    ) -> anyhow::Result<()> {
        let targets = planes.targets;
        if (targets.width, targets.height, targets.chroma) != (self.width, self.height, self.chroma)
        {
            bail!("the converted planes are not the picture's size");
        }
        let cuda = &self.library.cuda;
        let _context = ContextGuard::push(self.library)?;
        copy.register(self.library, targets.generation, &targets.textures)?;
        // SAFETY: the resources are registered with this context.
        let result = unsafe {
            (cuda.graphics_map_resources)(
                copy.resources.len() as c_uint,
                copy.resources.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        cuda_check(result, "cuGraphicsMapResources")?;
        let copied = (|| {
            let (width, height) = (self.width as usize, self.height as usize);
            // Each texture's row width in bytes, row count, and the row
            // its plane starts at.
            let planes: Vec<(usize, usize, usize)> = match self.chroma {
                ChromaMode::Yuv420 => vec![(width, height, 0), (width, height / 2, height)],
                ChromaMode::Yuv444 => (0..3)
                    .map(|plane| (width, height, plane * height))
                    .collect(),
            };
            for (&resource, (width_in_bytes, rows, first_row)) in copy.resources.iter().zip(planes)
            {
                let mut array = ptr::null_mut();
                // SAFETY: the resource is mapped.
                let result = unsafe {
                    (cuda.graphics_sub_resource_get_mapped_array)(&mut array, resource, 0, 0)
                };
                cuda_check(result, "cuGraphicsSubResourceGetMappedArray")?;
                let mut parameters: sys::CUDA_MEMCPY2D = sys::zeroed();
                parameters.src_memory_type = sys::CU_MEMORYTYPE_ARRAY;
                parameters.src_array = array;
                parameters.dst_memory_type = sys::CU_MEMORYTYPE_DEVICE;
                parameters.dst_device = self.pointer;
                parameters.dst_pitch = self.pitch;
                parameters.dst_y = first_row;
                parameters.width_in_bytes = width_in_bytes;
                parameters.height = rows;
                // SAFETY: the array is mapped, and the destination holds
                // these rows at this pitch.
                cuda_check(unsafe { (cuda.memcpy_2d)(&parameters) }, "cuMemcpy2D")?;
            }
            anyhow::Ok(())
        })();
        // SAFETY: mapped above.
        let result = unsafe {
            (cuda.graphics_unmap_resources)(
                copy.resources.len() as c_uint,
                copy.resources.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        copied?;
        cuda_check(result, "cuGraphicsUnmapResources")
    }

    /// Copies the picture back into `picture`'s planes, for an encoder that
    /// reads pictures from memory.
    pub(super) fn download(&self, picture: &mut Picture) -> anyhow::Result<()> {
        let (width, height) = (self.width as usize, self.height as usize);
        let rows = rows(self.height, self.chroma);
        let mut packed = vec![0_u8; width * rows];
        let _context = ContextGuard::push(self.library)?;
        let mut parameters: sys::CUDA_MEMCPY2D = sys::zeroed();
        parameters.src_memory_type = sys::CU_MEMORYTYPE_DEVICE;
        parameters.src_device = self.pointer;
        parameters.src_pitch = self.pitch;
        parameters.dst_memory_type = sys::CU_MEMORYTYPE_HOST;
        parameters.dst_host = packed.as_mut_ptr().cast();
        parameters.dst_pitch = width;
        parameters.width_in_bytes = width;
        parameters.height = rows;
        // SAFETY: both sides hold `rows` rows of `width` bytes.
        cuda_check(
            unsafe { (self.library.cuda.memcpy_2d)(&parameters) },
            "cuMemcpy2D",
        )?;
        picture.width = width;
        picture.height = height;
        picture.chroma = self.chroma;
        let (luma, chroma) = packed.split_at(width * height);
        picture.y.clear();
        picture.y.extend_from_slice(luma);
        match self.chroma {
            ChromaMode::Yuv420 => {
                picture.u.clear();
                picture.v.clear();
                for pair in chroma.chunks_exact(2) {
                    picture.u.push(pair[0]);
                    picture.v.push(pair[1]);
                }
            }
            ChromaMode::Yuv444 => {
                let (u, v) = chroma.split_at(width * height);
                picture.u.clear();
                picture.u.extend_from_slice(u);
                picture.v.clear();
                picture.v.extend_from_slice(v);
            }
        }
        Ok(())
    }
}

impl Drop for DevicePicture {
    fn drop(&mut self) {
        if let Ok(_context) = ContextGuard::push(self.library) {
            // SAFETY: the memory was allocated in this context and nothing
            // reads it any more.
            unsafe { (self.library.cuda.mem_free)(self.pointer) };
        }
    }
}

/// The rows of a picture's planes, one after another.
fn rows(height: u32, chroma: ChromaMode) -> usize {
    match chroma {
        ChromaMode::Yuv420 => height as usize * 3 / 2,
        ChromaMode::Yuv444 => height as usize * 3,
    }
}

/// The converter's textures, registered with CUDA so they can be copied
/// from. They are registered again whenever the converter makes new ones.
#[derive(Default)]
pub(super) struct GlCopy {
    library: Option<&'static Library>,
    /// The generation of the converter's targets registered.
    generation: Option<u64>,
    resources: Vec<sys::CuGraphicsResource>,
}

// SAFETY: the resources belong to the CUDA context, and are used only with
// the converter's context current, by one thread at a time.
unsafe impl Send for GlCopy {}

const GL_TEXTURE_2D: c_uint = 0x0DE1;

impl GlCopy {
    /// Registers the textures of the targets of `generation` unless they
    /// already are. Called with both the GL and the CUDA context current.
    fn register(
        &mut self,
        library: &'static Library,
        generation: u64,
        textures: &[c_uint],
    ) -> anyhow::Result<()> {
        if self.generation == Some(generation) {
            return Ok(());
        }
        self.unregister();
        self.library = Some(library);
        for &texture in textures {
            let mut resource = ptr::null_mut();
            // SAFETY: the texture is the current GL context's.
            let result = unsafe {
                (library.cuda.graphics_gl_register_image)(
                    &mut resource,
                    texture,
                    GL_TEXTURE_2D,
                    sys::CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
                )
            };
            if let Err(error) = cuda_check(result, "cuGraphicsGLRegisterImage") {
                self.unregister();
                return Err(error);
            }
            self.resources.push(resource);
        }
        self.generation = Some(generation);
        Ok(())
    }

    /// Unregisters the textures. Called with the GL context current, before
    /// the textures go.
    pub(super) fn unregister(&mut self) {
        if let Some(library) = self.library
            && !self.resources.is_empty()
            && let Ok(_context) = ContextGuard::push(library)
        {
            for resource in self.resources.drain(..) {
                // SAFETY: the resource was registered and is not mapped.
                unsafe { (library.cuda.graphics_unregister_resource)(resource) };
            }
        }
        self.resources.clear();
        self.generation = None;
    }
}

/// Copies rows of `width` bytes from a packed plane into one `pitch` wide.
fn copy_plane(target: &mut [u8], pitch: usize, source: &[u8], width: usize) {
    if width == 0 {
        return;
    }
    for (target, source) in target.chunks_mut(pitch).zip(source.chunks_exact(width)) {
        target[..width].copy_from_slice(source);
    }
}

/// How much finer the color is quantized than H.264 and HEVC would pair with
/// the brightness.
const CHROMA_QP_OFFSET: i8 = -6;

/// Constant bitrate with a single-frame buffer, as the Windows encoder
/// asks of Media Foundation, with its 16 KiB floor.
///
/// A keyframe has to fit that buffer, so it is coarse, and what it rounds
/// away most visibly is the faint color of dark, flat areas: a dark gray
/// desktop turns pink, until the frames after it repair it from the top down.
/// Adaptive quantization and the chroma offset spend the bits there instead.
fn set_rate(rate: &mut sys::NV_ENC_RC_PARAMS, frames_per_second: u32, bits_per_second: u32) {
    let bits_per_second = bits_per_second.max(1);
    let frame_bits = (bits_per_second.div_ceil(frames_per_second.max(1))).max(16 * 1024 * 8);
    rate.version = sys::NV_ENC_RC_PARAMS_VER;
    rate.rate_control_mode = sys::NV_ENC_PARAMS_RC_CBR;
    rate.average_bit_rate = bits_per_second;
    rate.max_bit_rate = bits_per_second;
    rate.vbv_buffer_size = frame_bits;
    rate.vbv_initial_delay = frame_bits;
    rate.flags |= sys::RC_ENABLE_AQ;
    rate.cb_qp_index_offset = CHROMA_QP_OFFSET;
    rate.cr_qp_index_offset = CHROMA_QP_OFFSET;
}

/// The preset's configuration, changed for remote desktop streaming.
fn configure(
    config: &mut sys::NV_ENC_CONFIG,
    codec: Codec,
    chroma: ChromaMode,
    frames_per_second: u32,
    bits_per_second: u32,
) {
    config.version = sys::NV_ENC_CONFIG_VER;
    // Only the viewer asks for keyframes, and nothing is reordered.
    config.gop_length = sys::NVENC_INFINITE_GOPLENGTH;
    config.frame_interval_p = 1;
    config.frame_field_mode = sys::NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
    set_rate(&mut config.rc_params, frames_per_second, bits_per_second);
    let chroma_format = match chroma {
        ChromaMode::Yuv420 => 1,
        ChromaMode::Yuv444 => 3,
    };
    // The BT.709 limited range the pictures are converted with.
    let vui = sys::NV_ENC_CONFIG_VUI_PARAMETERS {
        overscan_info_present_flag: 0,
        overscan_info: 0,
        video_signal_type_present_flag: 1,
        video_format: sys::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED,
        video_full_range_flag: 0,
        colour_description_present_flag: 1,
        colour_primaries: sys::NV_ENC_VUI_BT709,
        transfer_characteristics: sys::NV_ENC_VUI_BT709,
        colour_matrix: sys::NV_ENC_VUI_BT709,
        chroma_sample_location_flag: 0,
        chroma_sample_location_top: 0,
        chroma_sample_location_bot: 0,
        bitstream_restriction_flag: 0,
        timing_info_present_flag: 0,
        num_unit_in_ticks: 0,
        time_scale: 0,
        reserved: [0; 12],
    };
    match codec {
        Codec::H264 => {
            config.profile_guid = match chroma {
                ChromaMode::Yuv420 => sys::NV_ENC_H264_PROFILE_HIGH_GUID,
                ChromaMode::Yuv444 => sys::NV_ENC_H264_PROFILE_HIGH_444_GUID,
            };
            // SAFETY: the configuration is H.264's, as the preset was read
            // for that codec.
            let h264 = unsafe { &mut config.encode_codec_config.h264 };
            h264.flags |= sys::H264_REPEAT_SPSPPS;
            h264.idr_period = sys::NVENC_INFINITE_GOPLENGTH;
            h264.chroma_format_idc = chroma_format;
            h264.vui = vui;
        }
        Codec::H265 => {
            config.profile_guid = match chroma {
                ChromaMode::Yuv420 => sys::NV_ENC_HEVC_PROFILE_MAIN_GUID,
                ChromaMode::Yuv444 => sys::NV_ENC_HEVC_PROFILE_FREXT_GUID,
            };
            // SAFETY: as above, for HEVC.
            let hevc = unsafe { &mut config.encode_codec_config.hevc };
            hevc.flags = (hevc.flags & !sys::HEVC_CHROMA_FORMAT_MASK)
                | sys::HEVC_REPEAT_SPSPPS
                | (chroma_format << sys::HEVC_CHROMA_FORMAT_SHIFT);
            hevc.idr_period = sys::NVENC_INFINITE_GOPLENGTH;
            hevc.vui = vui;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session of the smallest size the GPU encodes, or `None` without
    /// NVENC.
    fn smallest() -> Option<Session> {
        let mut session = match Session::open(Codec::H264, ChromaMode::Yuv420) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("skipped: {error:#}");
                return None;
            }
        };
        let (width, height) = session.limits().min;
        session
            .initialize(width.max(2), height.max(2), 30, 100_000)
            .unwrap();
        Some(session)
    }

    /// A dark desktop: rows of text on a gray with a little purple in it, as
    /// RGBX.
    fn dark_desktop(width: usize, height: usize) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                // Strokes two pixels wide, of a different letter each time.
                let letter = (x / 12 * 31 + y / 24 * 17) % 251;
                let stroke = letter * (1 + y % 24 / 2 * 5 + x % 12 / 2 * 3) % 7 < 3;
                let text = y % 24 < 14 && x % 12 < 10 && x % 640 < 150 && stroke;
                pixels.extend(if text {
                    [210, 208, 216, 255]
                } else {
                    [24, 22, 30, 255]
                });
            }
        }
        pixels
    }

    #[test]
    fn a_starved_keyframe_keeps_the_color_of_a_dark_desktop() {
        use super::super::{BandPool, PictureFit, PixelLayout, RawFrame};
        use std::io::Write;
        use std::process::{Command, Stdio};

        const WIDTH: usize = 2560;
        const HEIGHT: usize = 1440;
        let desktop = dark_desktop(WIDTH, HEIGHT);
        let mut picture = Picture::default();
        picture.convert(
            &RawFrame {
                data: &desktop,
                width: WIDTH as u32,
                height: HEIGHT as u32,
                stride: WIDTH * 4,
                layout: PixelLayout::Rgbx,
                timestamp_us: 1,
            },
            ChromaMode::Yuv420,
            PictureFit::from((WIDTH as u32, HEIGHT as u32)),
            &BandPool::new(4),
        );
        for (codec, format) in [(Codec::H264, "h264"), (Codec::H265, "hevc")] {
            let mut session = match Session::open(codec, ChromaMode::Yuv420) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("skipped: {error:#}");
                    return;
                }
            };
            session
                .initialize(WIDTH as u32, HEIGHT as u32, 60, 22_000_000)
                .unwrap();
            let mut keyframe = Vec::new();
            session.encode(&picture, true, &mut keyframe).unwrap();
            let decoder = Command::new("ffmpeg")
                .args(["-v", "error", "-f", format, "-i", "-"])
                .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn();
            let Ok(mut decoder) = decoder else {
                eprintln!("skipped: no ffmpeg");
                return;
            };
            decoder.stdin.take().unwrap().write_all(&keyframe).unwrap();
            let decoded = decoder.wait_with_output().unwrap().stdout;
            assert_eq!(decoded.len(), WIDTH * HEIGHT * 3 / 2);
            // The lower half is all text on the dark gray.
            let (u, v) = decoded[WIDTH * HEIGHT..].split_at(WIDTH * HEIGHT / 4);
            let half = u.len() / 2;
            let off = std::iter::zip(&u[half..], &picture.u[half..])
                .chain(std::iter::zip(&v[half..], &picture.v[half..]))
                .filter(|(decoded, drawn)| decoded.abs_diff(**drawn) >= 2)
                .count();
            let percent = off * 100 / (half * 2);
            eprintln!("{codec:?}: {} bytes, {percent}% tinted", keyframe.len());
            assert!(percent < 15, "{codec:?} tinted {percent}% of the desktop");
        }
    }

    #[test]
    fn a_session_destroyed_while_a_later_one_is_open_leaves_the_process_running() {
        // NVIDIA's bug 6610402: destroying the process's first session
        // while another is open crashed it about a second later.
        let Some(first) = smallest() else {
            return;
        };
        let Some(second) = smallest() else {
            return;
        };
        drop(first);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        drop(second);
    }

    #[test]
    fn sessions_opened_after_all_others_closed_are_as_safe() {
        // Every session closed, the next ones open a new first session.
        let Some(alone) = smallest() else {
            return;
        };
        drop(alone);
        let (Some(first), Some(second)) = (smallest(), smallest()) else {
            return;
        };
        drop(first);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        drop(second);
    }
}
