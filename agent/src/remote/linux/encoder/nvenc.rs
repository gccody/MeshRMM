//! Hardware encoding on NVIDIA GPUs with NVENC, through the driver's
//! `libnvidia-encode.so.1` and `libcuda.so.1`, which are loaded when first
//! needed so the Agent runs, and encodes in software, on computers without
//! them.
//!
//! The encoder runs in its own CUDA context on the first GPU, configured as
//! the Windows encoder is: constant bitrate with a single-frame buffer, the
//! ultra-low-latency tuning, no B-frames, and keyframes only on request,
//! each with the parameter sets before it. Pictures are converted on the CPU
//! and copied into an input buffer NVENC allocates; the driver uploads it.
mod sys;

use std::ffi::{CStr, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;

use anyhow::{Context, bail};
use meshrmm_protocol::{ChromaMode, Codec};

use super::Picture;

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
    ctx_create: sys::CuCtxCreate,
    ctx_destroy: sys::CuCtxDestroy,
    ctx_pop_current: sys::CuCtxPopCurrent,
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
            ctx_create: *cuda_library.get(b"cuCtxCreate_v2\0")?,
            ctx_destroy: *cuda_library.get(b"cuCtxDestroy_v2\0")?,
            ctx_pop_current: *cuda_library.get(b"cuCtxPopCurrent_v2\0")?,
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

/// The largest and smallest pictures an encoder takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub max: (u32, u32),
    pub min: (u32, u32),
}

/// An NVENC session on its own CUDA context, opened and checked for the
/// codec and chroma, and initialized once the picture size is known.
pub(super) struct Session {
    library: &'static Library,
    context: sys::CuContext,
    encoder: sys::Encoder,
    codec: Codec,
    chroma: ChromaMode,
    limits: Limits,
    live_bitrate: bool,
    /// Boxed: the initialization parameters are large.
    running: Option<Box<Running>>,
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
}

impl Session {
    /// Opens a session for `codec` and `chroma` on the first GPU. Fails
    /// when there is no NVIDIA driver, no GPU or no encoder for them.
    pub(super) fn open(codec: Codec, chroma: ChromaMode) -> anyhow::Result<Self> {
        let library = library().map_err(|error| anyhow::anyhow!("{error}"))?;
        let context = create_context(library)?;
        let mut session = Self {
            library,
            context,
            encoder: ptr::null_mut(),
            codec,
            chroma,
            limits: Limits {
                max: (0, 0),
                min: (0, 0),
            },
            live_bitrate: false,
            running: None,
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
        // context lives until the session is destroyed in `drop`.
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
        self.upload(picture, running.input, running.height)?;
        let api = &self.library.api;
        let encode = function(api.encode_picture, "nvEncEncodePicture")?;
        let lock = function(api.lock_bitstream, "nvEncLockBitstream")?;
        let unlock = function(api.unlock_bitstream, "nvEncUnlockBitstream")?;
        let running = self.running.as_mut().expect("checked above");
        let mut parameters: sys::NV_ENC_PIC_PARAMS = sys::zeroed();
        parameters.version = sys::NV_ENC_PIC_PARAMS_VER;
        parameters.input_width = running.width;
        parameters.input_height = running.height;
        parameters.input_pitch = 0;
        parameters.frame_idx = running.frame;
        parameters.input_time_stamp = u64::from(running.frame);
        parameters.input_buffer = running.input;
        parameters.output_bitstream = running.bitstream;
        parameters.buffer_fmt = match self.chroma {
            ChromaMode::Yuv420 => sys::NV_ENC_BUFFER_FORMAT_IYUV,
            ChromaMode::Yuv444 => sys::NV_ENC_BUFFER_FORMAT_YUV444,
        };
        parameters.picture_struct = sys::NV_ENC_PIC_STRUCT_FRAME;
        if keyframe {
            parameters.encode_pic_flags =
                sys::NV_ENC_PIC_FLAG_FORCEIDR | sys::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        running.frame = running.frame.wrapping_add(1);
        let bitstream_buffer = running.bitstream;
        // SAFETY: the buffers belong to this initialized session, and the
        // input was unlocked after the picture was copied in.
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
                // SAFETY: the buffers belong to this session and are no
                // longer locked.
                unsafe {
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
        // SAFETY: the context was created for this session, which no
        // longer uses it.
        unsafe { (self.library.cuda.ctx_destroy)(self.context) };
    }
}

/// Speed over compression, as on Windows and as Sunshine streams; NVENC's
/// third preset still encodes 4K at well over 60 frames a second on the
/// GPUs that have the encoder.
const PRESET: sys::Guid = sys::NV_ENC_PRESET_P3_GUID;

/// A CUDA context on the first GPU, not current on any thread.
fn create_context(library: &Library) -> anyhow::Result<sys::CuContext> {
    let cuda = &library.cuda;
    let mut count = 0;
    // SAFETY: CUDA was initialized when the library loaded; the out
    // pointers are valid.
    unsafe {
        if (cuda.device_get_count)(&mut count) != sys::CUDA_SUCCESS || count < 1 {
            bail!("CUDA found no NVIDIA GPU");
        }
        let mut device = 0;
        let result = (cuda.device_get)(&mut device, 0);
        if result != sys::CUDA_SUCCESS {
            bail!("CUDA could not open the GPU (error {result})");
        }
        let mut context = ptr::null_mut();
        let result = (cuda.ctx_create)(&mut context, 0, device);
        if result != sys::CUDA_SUCCESS {
            bail!("CUDA could not create a context on the GPU (error {result})");
        }
        // Created current on this thread; the encoder runs on another.
        let mut popped = ptr::null_mut();
        (cuda.ctx_pop_current)(&mut popped);
        Ok(context)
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

/// Constant bitrate with a single-frame buffer, as the Windows encoder
/// asks of Media Foundation, with its 16 KiB floor.
fn set_rate(rate: &mut sys::NV_ENC_RC_PARAMS, frames_per_second: u32, bits_per_second: u32) {
    let bits_per_second = bits_per_second.max(1);
    let frame_bits = (bits_per_second.div_ceil(frames_per_second.max(1))).max(16 * 1024 * 8);
    rate.version = sys::NV_ENC_RC_PARAMS_VER;
    rate.rate_control_mode = sys::NV_ENC_PARAMS_RC_CBR;
    rate.average_bit_rate = bits_per_second;
    rate.max_bit_rate = bits_per_second;
    rate.vbv_buffer_size = frame_bits;
    rate.vbv_initial_delay = frame_bits;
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

/// Whether an NVIDIA GPU here encodes with NVENC; tests that need one skip
/// without it.
#[cfg(test)]
pub(super) fn available() -> bool {
    Session::open(Codec::H264, ChromaMode::Yuv420).is_ok()
}
