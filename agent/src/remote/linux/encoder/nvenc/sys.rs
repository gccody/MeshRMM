//! The parts of NVIDIA's Video Codec SDK 12.0 interface (`nvEncodeAPI.h`)
//! and of the CUDA driver API the encoder uses, written out by hand so
//! nothing links against NVIDIA's libraries at build time. Only the fields
//! the encoder sets or reads are named; the rest of each structure is kept
//! as reserved space of the same size. The sizes and offsets asserted at
//! the end were measured by compiling against the SDK 12.0 header.
//!
//! Version 12.0 is the oldest interface with everything used here, so any
//! driver from 520 on accepts it.
#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, c_void};

pub(super) type NvEncStatus = c_int;
pub(super) const NV_ENC_SUCCESS: NvEncStatus = 0;

pub(super) const NVENCAPI_MAJOR_VERSION: u32 = 12;
pub(super) const NVENCAPI_MINOR_VERSION: u32 = 0;
pub(super) const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

const fn struct_version(version: u32) -> u32 {
    NVENCAPI_VERSION | (version << 16) | (0x7 << 28)
}

pub(super) const NV_ENC_CAPS_PARAM_VER: u32 = struct_version(1);
pub(super) const NV_ENC_CONFIG_VER: u32 = struct_version(8) | (1 << 31);
pub(super) const NV_ENC_INITIALIZE_PARAMS_VER: u32 = struct_version(5) | (1 << 31);
pub(super) const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = struct_version(1) | (1 << 31);
pub(super) const NV_ENC_PRESET_CONFIG_VER: u32 = struct_version(4) | (1 << 31);
pub(super) const NV_ENC_PIC_PARAMS_VER: u32 = struct_version(6) | (1 << 31);
pub(super) const NV_ENC_LOCK_BITSTREAM_VER: u32 = struct_version(2);
pub(super) const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = struct_version(1);
pub(super) const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = struct_version(1);
pub(super) const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
pub(super) const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = struct_version(1);
pub(super) const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = struct_version(2);
pub(super) const NV_ENC_RC_PARAMS_VER: u32 = struct_version(1);
pub(super) const NV_ENC_REGISTER_RESOURCE_VER: u32 = struct_version(4);
pub(super) const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);

pub(super) const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
pub(super) const NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR: u32 = 1;
pub(super) const NV_ENC_INPUT_IMAGE: u32 = 0;

pub(super) const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub(super) const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub(super) const NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE: u32 = 20;
pub(super) const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub(super) const NV_ENC_CAPS_WIDTH_MIN: u32 = 45;
pub(super) const NV_ENC_CAPS_HEIGHT_MIN: u32 = 46;

pub(super) const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x1;
pub(super) const NV_ENC_BUFFER_FORMAT_IYUV: u32 = 0x100;
pub(super) const NV_ENC_BUFFER_FORMAT_YUV444: u32 = 0x1000;

pub(super) const NV_ENC_PARAMS_RC_CBR: u32 = 0x2;
/// `NV_ENC_RC_PARAMS::enableAQ`; an `aqStrength` of 0 lets the driver choose.
pub(super) const RC_ENABLE_AQ: u32 = 1 << 3;
pub(super) const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
pub(super) const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 1;
pub(super) const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
pub(super) const NV_ENC_PIC_TYPE_I: u32 = 2;
pub(super) const NV_ENC_PIC_TYPE_IDR: u32 = 3;
pub(super) const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub(super) const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
pub(super) const NV_ENC_PIC_FLAG_EOS: u32 = 0x8;
pub(super) const NVENC_INFINITE_GOPLENGTH: u32 = u32::MAX;

pub(super) const NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED: u32 = 5;
pub(super) const NV_ENC_VUI_BT709: u32 = 1;

/// `NV_ENC_CONFIG_H264`'s first word: write SPS and PPS before every IDR.
pub(super) const H264_REPEAT_SPSPPS: u32 = 1 << 12;
/// `NV_ENC_CONFIG_HEVC`'s flags word: write VPS, SPS and PPS before every
/// IDR, and the chroma format, two bits.
pub(super) const HEVC_REPEAT_SPSPPS: u32 = 1 << 7;
pub(super) const HEVC_CHROMA_FORMAT_SHIFT: u32 = 9;
pub(super) const HEVC_CHROMA_FORMAT_MASK: u32 = 0b11 << HEVC_CHROMA_FORMAT_SHIFT;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
    Guid {
        data1,
        data2,
        data3,
        data4,
    }
}

pub(super) const NV_ENC_CODEC_H264_GUID: Guid = guid(
    0x6bc82762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
pub(super) const NV_ENC_CODEC_HEVC_GUID: Guid = guid(
    0x790cdc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
pub(super) const NV_ENC_H264_PROFILE_HIGH_GUID: Guid = guid(
    0xe7cbc309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
pub(super) const NV_ENC_H264_PROFILE_HIGH_444_GUID: Guid = guid(
    0x7ac663cb,
    0xa598,
    0x4960,
    [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
);
pub(super) const NV_ENC_HEVC_PROFILE_MAIN_GUID: Guid = guid(
    0xb514c39a,
    0xb55b,
    0x40fa,
    [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);
pub(super) const NV_ENC_HEVC_PROFILE_FREXT_GUID: Guid = guid(
    0x51ec32b5,
    0x1b4c,
    0x453c,
    [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
);
pub(super) const NV_ENC_PRESET_P1_GUID: Guid = guid(
    0xfc0a8d3e,
    0x45f8,
    0x4cf8,
    [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
);
pub(super) const NV_ENC_PRESET_P2_GUID: Guid = guid(
    0xf581cfb8,
    0x88d6,
    0x4381,
    [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
);
pub(super) const NV_ENC_PRESET_P3_GUID: Guid = guid(
    0x36850110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
);
pub(super) const NV_ENC_PRESET_P4_GUID: Guid = guid(
    0x90a7b826,
    0xdf06,
    0x4862,
    [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
);

#[repr(C)]
pub(super) struct NV_ENC_CAPS_PARAM {
    pub version: u32,
    pub caps_to_query: u32,
    pub reserved: [u32; 62],
}

#[repr(C)]
pub(super) struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    pub version: u32,
    pub device_type: u32,
    pub device: *mut c_void,
    pub reserved: *mut c_void,
    pub api_version: u32,
    pub reserved1: [u32; 253],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
pub(super) struct NV_ENC_CREATE_INPUT_BUFFER {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub memory_heap: u32,
    pub buffer_fmt: u32,
    pub reserved: u32,
    pub input_buffer: *mut c_void,
    pub sys_mem_buffer: *mut c_void,
    pub reserved1: [u32; 57],
    pub reserved2: [*mut c_void; 63],
}

#[repr(C)]
pub(super) struct NV_ENC_CREATE_BITSTREAM_BUFFER {
    pub version: u32,
    pub size: u32,
    pub memory_heap: u32,
    pub reserved: u32,
    pub bitstream_buffer: *mut c_void,
    pub bitstream_buffer_ptr: *mut c_void,
    pub reserved1: [u32; 58],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_QP {
    pub inter_p: u32,
    pub inter_b: u32,
    pub intra: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_RC_PARAMS {
    pub version: u32,
    pub rate_control_mode: u32,
    pub const_qp: NV_ENC_QP,
    pub average_bit_rate: u32,
    pub max_bit_rate: u32,
    pub vbv_buffer_size: u32,
    pub vbv_initial_delay: u32,
    /// `enableMinQP` and the other single-bit flags, and `aqStrength`.
    pub flags: u32,
    /// From `minQP` to `alphaLayerBitrateRatio`.
    pub rest: [u32; 17],
    pub cb_qp_index_offset: i8,
    pub cr_qp_index_offset: i8,
    pub reserved2: u16,
    pub reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_CONFIG_VUI_PARAMETERS {
    pub overscan_info_present_flag: u32,
    pub overscan_info: u32,
    pub video_signal_type_present_flag: u32,
    pub video_format: u32,
    pub video_full_range_flag: u32,
    pub colour_description_present_flag: u32,
    pub colour_primaries: u32,
    pub transfer_characteristics: u32,
    pub colour_matrix: u32,
    pub chroma_sample_location_flag: u32,
    pub chroma_sample_location_top: u32,
    pub chroma_sample_location_bot: u32,
    pub bitstream_restriction_flag: u32,
    pub timing_info_present_flag: u32,
    pub num_unit_in_ticks: u32,
    pub time_scale: u32,
    pub reserved: [u32; 12],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_CONFIG_H264 {
    /// `enableTemporalSVC` and the other single-bit flags.
    pub flags: u32,
    pub level: u32,
    pub idr_period: u32,
    pub separate_colour_plane_flag: u32,
    pub disable_deblocking_filter_idc: u32,
    pub num_temporal_layers: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub adaptive_transform_mode: u32,
    pub fmo_mode: u32,
    pub bdirect_mode: u32,
    pub entropy_coding_mode: u32,
    pub stereo_mode: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub vui: NV_ENC_CONFIG_VUI_PARAMETERS,
    pub ltr_num_frames: u32,
    pub ltr_trust_mode: u32,
    pub chroma_format_idc: u32,
    pub max_temporal_layers: u32,
    pub use_b_frames_as_ref: u32,
    pub num_ref_l0: u32,
    pub num_ref_l1: u32,
    pub reserved1: [u32; 267],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_CONFIG_HEVC {
    pub level: u32,
    pub tier: u32,
    pub min_cu_size: u32,
    pub max_cu_size: u32,
    /// `useConstrainedIntraPred` and the other bit fields, among them
    /// `chromaFormatIDC`.
    pub flags: u32,
    pub idr_period: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames_in_dpb: u32,
    pub ltr_num_frames: u32,
    pub vps_id: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub max_temporal_layers_minus1: u32,
    pub vui: NV_ENC_CONFIG_VUI_PARAMETERS,
    pub ltr_trust_mode: u32,
    pub use_b_frames_as_ref: u32,
    pub num_ref_l0: u32,
    pub num_ref_l1: u32,
    pub reserved1: [u32; 214],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) union NV_ENC_CODEC_CONFIG {
    pub h264: NV_ENC_CONFIG_H264,
    pub hevc: NV_ENC_CONFIG_HEVC,
    pub reserved: [u32; 320],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_CONFIG {
    pub version: u32,
    pub profile_guid: Guid,
    pub gop_length: u32,
    pub frame_interval_p: i32,
    pub mono_chrome_encoding: u32,
    pub frame_field_mode: u32,
    pub mv_precision: u32,
    pub rc_params: NV_ENC_RC_PARAMS,
    pub encode_codec_config: NV_ENC_CODEC_CONFIG,
    pub reserved: [u32; 278],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NV_ENC_INITIALIZE_PARAMS {
    pub version: u32,
    pub encode_guid: Guid,
    pub preset_guid: Guid,
    pub encode_width: u32,
    pub encode_height: u32,
    pub dar_width: u32,
    pub dar_height: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub enable_encode_async: u32,
    pub enable_ptd: u32,
    /// `reportSliceOffsets` and the other single-bit flags.
    pub flags: u32,
    pub priv_data_size: u32,
    pub priv_data: *mut c_void,
    pub encode_config: *mut NV_ENC_CONFIG,
    pub max_encode_width: u32,
    pub max_encode_height: u32,
    /// `maxMEHintCountsPerBlock[2]`.
    pub max_me_hint_counts_per_block: [u32; 8],
    pub tuning_info: u32,
    pub buffer_format: u32,
    pub reserved: [u32; 287],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
pub(super) struct NV_ENC_RECONFIGURE_PARAMS {
    pub version: u32,
    pub re_init_encode_params: NV_ENC_INITIALIZE_PARAMS,
    /// `resetEncoder` (bit 0) and `forceIDR` (bit 1).
    pub flags: u32,
}

#[repr(C)]
pub(super) struct NV_ENC_PRESET_CONFIG {
    pub version: u32,
    pub preset_cfg: NV_ENC_CONFIG,
    pub reserved1: [u32; 255],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
pub(super) struct NV_ENC_PIC_PARAMS {
    pub version: u32,
    pub input_width: u32,
    pub input_height: u32,
    pub input_pitch: u32,
    pub encode_pic_flags: u32,
    pub frame_idx: u32,
    pub input_time_stamp: u64,
    pub input_duration: u64,
    pub input_buffer: *mut c_void,
    pub output_bitstream: *mut c_void,
    pub completion_event: *mut c_void,
    pub buffer_fmt: u32,
    pub picture_struct: u32,
    pub picture_type: u32,
    /// From `codecPicParams` on, all left zero.
    pub rest: [u64; 410],
}

#[repr(C)]
pub(super) struct NV_ENC_LOCK_BITSTREAM {
    pub version: u32,
    /// `doNotWait` and the other single-bit flags.
    pub flags: u32,
    pub output_bitstream: *mut c_void,
    pub slice_offsets: *mut u32,
    pub frame_idx: u32,
    pub hw_encode_status: u32,
    pub num_slices: u32,
    pub bitstream_size_in_bytes: u32,
    pub output_time_stamp: u64,
    pub output_duration: u64,
    pub bitstream_buffer_ptr: *mut c_void,
    pub picture_type: u32,
    /// From `pictureStruct` to `reserved1`.
    pub rest: [u32; 241],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
pub(super) struct NV_ENC_LOCK_INPUT_BUFFER {
    pub version: u32,
    /// `doNotWait` and reserved bits.
    pub flags: u32,
    pub input_buffer: *mut c_void,
    pub buffer_data_ptr: *mut c_void,
    pub pitch: u32,
    pub reserved1: [u32; 251],
    pub reserved2: [*mut c_void; 64],
}

/// `NV_ENC_REGISTER_RESOURCE`.
#[repr(C)]
pub(super) struct NV_ENC_REGISTER_RESOURCE {
    pub version: u32,
    pub resource_type: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub sub_resource_index: u32,
    pub resource_to_register: *mut c_void,
    pub registered_resource: *mut c_void,
    pub buffer_format: u32,
    pub buffer_usage: u32,
    pub input_fence_point: *mut c_void,
    pub reserved1: [u32; 247],
    pub reserved2: [*mut c_void; 61],
}

/// `NV_ENC_MAP_INPUT_RESOURCE`.
#[repr(C)]
pub(super) struct NV_ENC_MAP_INPUT_RESOURCE {
    pub version: u32,
    pub sub_resource_index: u32,
    pub input_resource: *mut c_void,
    pub registered_resource: *mut c_void,
    pub mapped_resource: *mut c_void,
    pub mapped_buffer_fmt: u32,
    pub reserved1: [u32; 251],
    pub reserved2: [*mut c_void; 63],
}

pub(super) type Encoder = *mut c_void;

type GetEncodeGuidCount = unsafe extern "C" fn(Encoder, *mut u32) -> NvEncStatus;
type GetEncodeGuids = unsafe extern "C" fn(Encoder, *mut Guid, u32, *mut u32) -> NvEncStatus;
type GetEncodeCaps =
    unsafe extern "C" fn(Encoder, Guid, *mut NV_ENC_CAPS_PARAM, *mut c_int) -> NvEncStatus;
type InitializeEncoder =
    unsafe extern "C" fn(Encoder, *mut NV_ENC_INITIALIZE_PARAMS) -> NvEncStatus;
type CreateInputBuffer =
    unsafe extern "C" fn(Encoder, *mut NV_ENC_CREATE_INPUT_BUFFER) -> NvEncStatus;
type DestroyBuffer = unsafe extern "C" fn(Encoder, *mut c_void) -> NvEncStatus;
type CreateBitstreamBuffer =
    unsafe extern "C" fn(Encoder, *mut NV_ENC_CREATE_BITSTREAM_BUFFER) -> NvEncStatus;
type EncodePicture = unsafe extern "C" fn(Encoder, *mut NV_ENC_PIC_PARAMS) -> NvEncStatus;
type LockBitstream = unsafe extern "C" fn(Encoder, *mut NV_ENC_LOCK_BITSTREAM) -> NvEncStatus;
type LockInputBuffer = unsafe extern "C" fn(Encoder, *mut NV_ENC_LOCK_INPUT_BUFFER) -> NvEncStatus;
type DestroyEncoder = unsafe extern "C" fn(Encoder) -> NvEncStatus;
type OpenEncodeSessionEx =
    unsafe extern "C" fn(*mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, *mut Encoder) -> NvEncStatus;
type ReconfigureEncoder =
    unsafe extern "C" fn(Encoder, *mut NV_ENC_RECONFIGURE_PARAMS) -> NvEncStatus;
type RegisterResource = unsafe extern "C" fn(Encoder, *mut NV_ENC_REGISTER_RESOURCE) -> NvEncStatus;
type MapInputResource =
    unsafe extern "C" fn(Encoder, *mut NV_ENC_MAP_INPUT_RESOURCE) -> NvEncStatus;
type GetLastErrorString = unsafe extern "C" fn(Encoder) -> *const c_char;
type GetEncodePresetConfigEx =
    unsafe extern "C" fn(Encoder, Guid, Guid, u32, *mut NV_ENC_PRESET_CONFIG) -> NvEncStatus;

/// `NV_ENCODE_API_FUNCTION_LIST`: what `NvEncodeAPICreateInstance` fills.
#[repr(C)]
pub(super) struct NV_ENCODE_API_FUNCTION_LIST {
    pub version: u32,
    pub reserved: u32,
    pub open_encode_session: *mut c_void,
    pub get_encode_guid_count: Option<GetEncodeGuidCount>,
    pub get_encode_profile_guid_count: *mut c_void,
    pub get_encode_profile_guids: *mut c_void,
    pub get_encode_guids: Option<GetEncodeGuids>,
    pub get_input_format_count: *mut c_void,
    pub get_input_formats: *mut c_void,
    pub get_encode_caps: Option<GetEncodeCaps>,
    pub get_encode_preset_count: *mut c_void,
    pub get_encode_preset_guids: *mut c_void,
    pub get_encode_preset_config: *mut c_void,
    pub initialize_encoder: Option<InitializeEncoder>,
    pub create_input_buffer: Option<CreateInputBuffer>,
    pub destroy_input_buffer: Option<DestroyBuffer>,
    pub create_bitstream_buffer: Option<CreateBitstreamBuffer>,
    pub destroy_bitstream_buffer: Option<DestroyBuffer>,
    pub encode_picture: Option<EncodePicture>,
    pub lock_bitstream: Option<LockBitstream>,
    pub unlock_bitstream: Option<DestroyBuffer>,
    pub lock_input_buffer: Option<LockInputBuffer>,
    pub unlock_input_buffer: Option<DestroyBuffer>,
    pub get_encode_stats: *mut c_void,
    pub get_sequence_params: *mut c_void,
    pub register_async_event: *mut c_void,
    pub unregister_async_event: *mut c_void,
    pub map_input_resource: Option<MapInputResource>,
    pub unmap_input_resource: Option<DestroyBuffer>,
    pub destroy_encoder: Option<DestroyEncoder>,
    pub invalidate_ref_frames: *mut c_void,
    pub open_encode_session_ex: Option<OpenEncodeSessionEx>,
    pub register_resource: Option<RegisterResource>,
    pub unregister_resource: Option<DestroyBuffer>,
    pub reconfigure_encoder: Option<ReconfigureEncoder>,
    pub reserved1: *mut c_void,
    pub create_mv_buffer: *mut c_void,
    pub destroy_mv_buffer: *mut c_void,
    pub run_motion_estimation_only: *mut c_void,
    pub get_last_error_string: Option<GetLastErrorString>,
    pub set_io_cuda_streams: *mut c_void,
    pub get_encode_preset_config_ex: Option<GetEncodePresetConfigEx>,
    pub get_sequence_param_ex: *mut c_void,
    pub reserved2: [*mut c_void; 277],
}

pub(super) type NvEncodeApiCreateInstance =
    unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NvEncStatus;
pub(super) type NvEncodeApiGetMaxSupportedVersion = unsafe extern "C" fn(*mut u32) -> NvEncStatus;

/// CUDA driver API: `CUresult`, `CUdevice` and `CUcontext`.
pub(super) type CuResult = c_int;
pub(super) const CUDA_SUCCESS: CuResult = 0;
pub(super) type CuDevice = c_int;
pub(super) type CuContext = *mut c_void;

pub(super) type CuInit = unsafe extern "C" fn(u32) -> CuResult;
pub(super) type CuDeviceGetCount = unsafe extern "C" fn(*mut c_int) -> CuResult;
pub(super) type CuDeviceGet = unsafe extern "C" fn(*mut CuDevice, c_int) -> CuResult;
pub(super) type CuCtxCreate = unsafe extern "C" fn(*mut CuContext, u32, CuDevice) -> CuResult;
pub(super) type CuCtxDestroy = unsafe extern "C" fn(CuContext) -> CuResult;
pub(super) type CuCtxPopCurrent = unsafe extern "C" fn(*mut CuContext) -> CuResult;
pub(super) type CuCtxPushCurrent = unsafe extern "C" fn(CuContext) -> CuResult;
pub(super) type CuDevicePrimaryCtxRetain =
    unsafe extern "C" fn(*mut CuContext, CuDevice) -> CuResult;

/// `CUdeviceptr`, `CUarray` and `CUgraphicsResource`.
pub(super) type CuDevicePtr = u64;
pub(super) type CuArray = *mut c_void;
pub(super) type CuGraphicsResource = *mut c_void;
pub(super) const CU_MEMORYTYPE_HOST: u32 = 1;
pub(super) const CU_MEMORYTYPE_DEVICE: u32 = 2;
pub(super) const CU_MEMORYTYPE_ARRAY: u32 = 3;
pub(super) const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: u32 = 1;

/// `CUDA_MEMCPY2D`.
#[repr(C)]
pub(super) struct CUDA_MEMCPY2D {
    pub src_x_in_bytes: usize,
    pub src_y: usize,
    pub src_memory_type: u32,
    pub src_host: *const c_void,
    pub src_device: CuDevicePtr,
    pub src_array: CuArray,
    pub src_pitch: usize,
    pub dst_x_in_bytes: usize,
    pub dst_y: usize,
    pub dst_memory_type: u32,
    pub dst_host: *mut c_void,
    pub dst_device: CuDevicePtr,
    pub dst_array: CuArray,
    pub dst_pitch: usize,
    pub width_in_bytes: usize,
    pub height: usize,
}

pub(super) type CuMemAllocPitch =
    unsafe extern "C" fn(*mut CuDevicePtr, *mut usize, usize, usize, u32) -> CuResult;
pub(super) type CuMemFree = unsafe extern "C" fn(CuDevicePtr) -> CuResult;
pub(super) type CuMemcpy2D = unsafe extern "C" fn(*const CUDA_MEMCPY2D) -> CuResult;
pub(super) type CuGraphicsGlRegisterImage =
    unsafe extern "C" fn(*mut CuGraphicsResource, u32, u32, u32) -> CuResult;
pub(super) type CuGraphicsUnregisterResource = unsafe extern "C" fn(CuGraphicsResource) -> CuResult;
pub(super) type CuGraphicsMapResources =
    unsafe extern "C" fn(u32, *mut CuGraphicsResource, *mut c_void) -> CuResult;
pub(super) type CuGraphicsSubResourceGetMappedArray =
    unsafe extern "C" fn(*mut CuArray, CuGraphicsResource, u32, u32) -> CuResult;

/// Zeroed, as the SDK asks of every structure before its fields are set.
pub(super) fn zeroed<T>() -> T {
    // SAFETY: only used for the plain C structures above, of integers,
    // arrays, raw pointers and optional function pointers, for all of which
    // all zero bits are a valid value.
    unsafe { std::mem::zeroed() }
}

// Sizes and offsets measured with the SDK 12.0 header on x86-64; aarch64
// lays C structures out the same way.
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<Guid>() == 16);
    assert!(size_of::<NV_ENC_CAPS_PARAM>() == 256);
    assert!(size_of::<NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS>() == 1552);
    assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, device) == 8);
    assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, api_version) == 24);
    assert!(size_of::<NV_ENC_CREATE_INPUT_BUFFER>() == 776);
    assert!(offset_of!(NV_ENC_CREATE_INPUT_BUFFER, buffer_fmt) == 16);
    assert!(offset_of!(NV_ENC_CREATE_INPUT_BUFFER, input_buffer) == 24);
    assert!(size_of::<NV_ENC_CREATE_BITSTREAM_BUFFER>() == 776);
    assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, bitstream_buffer) == 16);
    assert!(size_of::<NV_ENC_RC_PARAMS>() == 128);
    assert!(offset_of!(NV_ENC_RC_PARAMS, average_bit_rate) == 20);
    assert!(offset_of!(NV_ENC_RC_PARAMS, vbv_initial_delay) == 32);
    assert!(offset_of!(NV_ENC_RC_PARAMS, rest) == 40);
    assert!(offset_of!(NV_ENC_RC_PARAMS, cb_qp_index_offset) == 108);
    assert!(size_of::<NV_ENC_CONFIG_VUI_PARAMETERS>() == 112);
    assert!(size_of::<NV_ENC_CONFIG_H264>() == 1792);
    assert!(offset_of!(NV_ENC_CONFIG_H264, level) == 4);
    assert!(offset_of!(NV_ENC_CONFIG_H264, idr_period) == 8);
    assert!(offset_of!(NV_ENC_CONFIG_H264, entropy_coding_mode) == 44);
    assert!(offset_of!(NV_ENC_CONFIG_H264, max_num_ref_frames) == 60);
    assert!(offset_of!(NV_ENC_CONFIG_H264, vui) == 72);
    assert!(offset_of!(NV_ENC_CONFIG_H264, chroma_format_idc) == 192);
    assert!(offset_of!(NV_ENC_CONFIG_H264, num_ref_l1) == 208);
    assert!(offset_of!(NV_ENC_CONFIG_H264, reserved1) == 212);
    assert!(offset_of!(NV_ENC_CONFIG_H264, reserved2) == 1280);
    assert!(size_of::<NV_ENC_CONFIG_HEVC>() == 1560);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, flags) == 16);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, idr_period) == 20);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, max_num_ref_frames_in_dpb) == 32);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, vui) == 64);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, num_ref_l1) == 188);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, reserved1) == 192);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, reserved2) == 1048);
    assert!(size_of::<NV_ENC_CODEC_CONFIG>() == 1792);
    assert!(size_of::<NV_ENC_CONFIG>() == 3584);
    assert!(offset_of!(NV_ENC_CONFIG, profile_guid) == 4);
    assert!(offset_of!(NV_ENC_CONFIG, gop_length) == 20);
    assert!(offset_of!(NV_ENC_CONFIG, frame_interval_p) == 24);
    assert!(offset_of!(NV_ENC_CONFIG, rc_params) == 40);
    assert!(offset_of!(NV_ENC_CONFIG, encode_codec_config) == 168);
    assert!(offset_of!(NV_ENC_CONFIG, reserved) == 1960);
    assert!(offset_of!(NV_ENC_CONFIG, reserved2) == 3072);
    assert!(size_of::<NV_ENC_INITIALIZE_PARAMS>() == 1808);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encode_guid) == 4);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encode_width) == 36);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, enable_ptd) == 64);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, priv_data) == 80);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encode_config) == 88);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, max_encode_width) == 96);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, tuning_info) == 136);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, buffer_format) == 140);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, reserved) == 144);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, reserved2) == 1296);
    assert!(size_of::<NV_ENC_RECONFIGURE_PARAMS>() == 1824);
    assert!(offset_of!(NV_ENC_RECONFIGURE_PARAMS, re_init_encode_params) == 8);
    assert!(size_of::<NV_ENC_PRESET_CONFIG>() == 5128);
    assert!(offset_of!(NV_ENC_PRESET_CONFIG, preset_cfg) == 8);
    assert!(offset_of!(NV_ENC_PRESET_CONFIG, reserved1) == 3592);
    assert!(size_of::<NV_ENC_PIC_PARAMS>() == 3360);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, input_time_stamp) == 24);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, input_buffer) == 40);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, output_bitstream) == 48);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, buffer_fmt) == 64);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, picture_type) == 72);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, rest) == 80);
    assert!(size_of::<NV_ENC_LOCK_BITSTREAM>() == 1544);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, output_bitstream) == 8);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, bitstream_size_in_bytes) == 36);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, output_time_stamp) == 40);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, bitstream_buffer_ptr) == 56);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, picture_type) == 64);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, reserved2) == 1032);
    assert!(size_of::<NV_ENC_LOCK_INPUT_BUFFER>() == 1544);
    assert!(offset_of!(NV_ENC_LOCK_INPUT_BUFFER, input_buffer) == 8);
    assert!(offset_of!(NV_ENC_LOCK_INPUT_BUFFER, buffer_data_ptr) == 16);
    assert!(offset_of!(NV_ENC_LOCK_INPUT_BUFFER, pitch) == 24);
    assert!(size_of::<NV_ENC_REGISTER_RESOURCE>() == 1536);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, resource_to_register) == 24);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, registered_resource) == 32);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, buffer_format) == 40);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, buffer_usage) == 44);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, reserved1) == 56);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, reserved2) == 1048);
    assert!(size_of::<NV_ENC_MAP_INPUT_RESOURCE>() == 1544);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, registered_resource) == 16);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, mapped_resource) == 24);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, mapped_buffer_fmt) == 32);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, reserved2) == 1040);
    assert!(size_of::<CUDA_MEMCPY2D>() == 128);
    assert!(offset_of!(CUDA_MEMCPY2D, dst_x_in_bytes) == 56);
    assert!(offset_of!(CUDA_MEMCPY2D, width_in_bytes) == 112);
    assert!(size_of::<NV_ENCODE_API_FUNCTION_LIST>() == 2552);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, map_input_resource) == 208);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, unmap_input_resource) == 216);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, register_resource) == 248);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, unregister_resource) == 256);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, open_encode_session) == 8);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, get_encode_caps) == 64);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, initialize_encoder) == 96);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, encode_picture) == 136);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, destroy_encoder) == 224);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, open_encode_session_ex) == 240);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, reconfigure_encoder) == 264);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, get_last_error_string) == 304);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, get_encode_preset_config_ex) == 320);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, reserved2) == 336);
    // The version words, as the header computes them.
    assert!(NV_ENC_CAPS_PARAM_VER == 1_879_113_740);
    assert!(NV_ENC_CONFIG_VER == 4_027_056_140);
    assert!(NV_ENC_INITIALIZE_PARAMS_VER == 4_026_859_532);
    assert!(NV_ENC_RECONFIGURE_PARAMS_VER == 4_026_597_388);
    assert!(NV_ENC_PRESET_CONFIG_VER == 4_026_793_996);
    assert!(NV_ENC_PIC_PARAMS_VER == 4_026_925_068);
    assert!(NV_ENC_LOCK_BITSTREAM_VER == 1_879_179_276);
    assert!(NV_ENCODE_API_FUNCTION_LIST_VER == 1_879_179_276);
    assert!(NV_ENC_REGISTER_RESOURCE_VER == 1_879_310_348);
    assert!(NV_ENC_MAP_INPUT_RESOURCE_VER == 1_879_310_348);
    // Bit fields, as GCC allocates them.
    assert!(H264_REPEAT_SPSPPS == 4096);
    assert!(HEVC_REPEAT_SPSPPS == 128);
    assert!(3 << HEVC_CHROMA_FORMAT_SHIFT == 1536);
};
