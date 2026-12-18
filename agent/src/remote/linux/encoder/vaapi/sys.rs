//! The parts of libva's interface (`va.h`, `va_drm.h`, `va_enc_h264.h` and
//! `va_enc_hevc.h`) the encoder uses, written out by hand so nothing links
//! against libva at build time. The structures are complete, bit fields
//! kept as the words that hold them; the sizes and offsets asserted at the
//! end were measured by compiling against libva 2.23's headers.
//!
//! libva 2.0 (VA-API 1.0) set these layouts, growing them since only into
//! their reserved space, so any `libva.so.2` takes them. Attributes added
//! later are answered as unsupported by older ones.
#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_int, c_uint, c_void};

pub(super) type VADisplay = *mut c_void;
pub(super) type VAStatus = c_int;
pub(super) type VAProfile = c_int;
pub(super) type VAEntrypoint = c_int;
pub(super) type VAConfigID = c_uint;
pub(super) type VAContextID = c_uint;
pub(super) type VASurfaceID = c_uint;
pub(super) type VABufferID = c_uint;
pub(super) type VAImageID = c_uint;

pub(super) const VA_STATUS_SUCCESS: VAStatus = 0;

pub(super) const VA_PROFILE_H264_MAIN: VAProfile = 6;
pub(super) const VA_PROFILE_H264_HIGH: VAProfile = 7;
pub(super) const VA_PROFILE_H264_CONSTRAINED_BASELINE: VAProfile = 13;
pub(super) const VA_PROFILE_HEVC_MAIN: VAProfile = 17;

pub(super) const VA_ENTRYPOINT_ENC_SLICE: VAEntrypoint = 6;
pub(super) const VA_ENTRYPOINT_ENC_SLICE_LP: VAEntrypoint = 8;

pub(super) const VA_CONFIG_ATTRIB_RT_FORMAT: c_int = 0;
pub(super) const VA_CONFIG_ATTRIB_RATE_CONTROL: c_int = 5;
pub(super) const VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS: c_int = 10;
pub(super) const VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES: c_int = 13;
pub(super) const VA_CONFIG_ATTRIB_MAX_PICTURE_WIDTH: c_int = 18;
pub(super) const VA_CONFIG_ATTRIB_MAX_PICTURE_HEIGHT: c_int = 19;
pub(super) const VA_CONFIG_ATTRIB_PREDICTION_DIRECTION: c_int = 39;
pub(super) const VA_CONFIG_ATTRIB_ENC_HEVC_FEATURES: c_int = 50;
pub(super) const VA_CONFIG_ATTRIB_ENC_HEVC_BLOCK_SIZES: c_int = 51;

pub(super) const VA_ATTRIB_NOT_SUPPORTED: u32 = 0x8000_0000;
pub(super) const VA_RT_FORMAT_YUV420: u32 = 0x1;
pub(super) const VA_RC_CBR: u32 = 0x2;
pub(super) const VA_ENC_PACKED_HEADER_SEQUENCE: u32 = 0x1;
pub(super) const VA_ENC_PACKED_HEADER_SLICE: u32 = 0x4;
pub(super) const VA_PREDICTION_DIRECTION_BI_NOT_EMPTY: u32 = 0x4;

/// `VAConfigAttribValEncHEVCFeatures` and `...BlockSizes` give each field
/// in two bits; a feature is one of these.
pub(super) const VA_FEATURE_NOT_SUPPORTED: u32 = 0;
pub(super) const VA_FEATURE_SUPPORTED: u32 = 1;
pub(super) const VA_FEATURE_REQUIRED: u32 = 2;

/// The two-bit fields of `VAConfigAttribValEncHEVCFeatures`, by position.
pub(super) mod hevc_feature {
    pub(in super::super) const AMP: u32 = 2;
    pub(in super::super) const SAO: u32 = 3;
    pub(in super::super) const PCM: u32 = 4;
    pub(in super::super) const TEMPORAL_MVP: u32 = 5;
    pub(in super::super) const STRONG_INTRA_SMOOTHING: u32 = 6;
    pub(in super::super) const SIGN_DATA_HIDING: u32 = 8;
    pub(in super::super) const CONSTRAINED_INTRA_PRED: u32 = 9;
    pub(in super::super) const TRANSFORM_SKIP: u32 = 10;
    pub(in super::super) const CU_QP_DELTA: u32 = 11;
}

/// The two-bit fields of `VAConfigAttribValEncHEVCBlockSizes`, by position.
pub(super) mod hevc_block_size {
    pub(in super::super) const LOG2_MAX_CTB_MINUS3: u32 = 0;
    pub(in super::super) const LOG2_MIN_CB_MINUS3: u32 = 2;
    pub(in super::super) const LOG2_MAX_TB_MINUS2: u32 = 3;
    pub(in super::super) const LOG2_MIN_TB_MINUS2: u32 = 4;
    pub(in super::super) const MAX_DEPTH_INTER: u32 = 5;
    pub(in super::super) const MAX_DEPTH_INTRA: u32 = 7;
}

/// Field `index` of a word of two-bit fields.
pub(super) fn two_bits(value: u32, index: u32) -> u32 {
    (value >> (2 * index)) & 0b11
}

pub(super) const VA_ENC_CODED_BUFFER_TYPE: c_int = 21;
pub(super) const VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE: c_int = 22;
pub(super) const VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE: c_int = 23;
pub(super) const VA_ENC_SLICE_PARAMETER_BUFFER_TYPE: c_int = 24;
pub(super) const VA_ENC_PACKED_HEADER_PARAMETER_BUFFER_TYPE: c_int = 25;
pub(super) const VA_ENC_PACKED_HEADER_DATA_BUFFER_TYPE: c_int = 26;
pub(super) const VA_ENC_MISC_PARAMETER_BUFFER_TYPE: c_int = 27;

pub(super) const VA_ENC_MISC_PARAMETER_TYPE_FRAME_RATE: u32 = 0;
pub(super) const VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL: u32 = 1;
pub(super) const VA_ENC_MISC_PARAMETER_TYPE_HRD: u32 = 5;

pub(super) const VA_ENC_PACKED_HEADER_TYPE_SEQUENCE: u32 = 1;
pub(super) const VA_ENC_PACKED_HEADER_TYPE_SLICE: u32 = 3;

pub(super) const VA_FOURCC_NV12: u32 = 0x3231_564e;
pub(super) const VA_LSB_FIRST: u32 = 1;
pub(super) const VA_SURFACE_ATTRIB_PIXEL_FORMAT: c_int = 1;
pub(super) const VA_SURFACE_ATTRIB_USAGE_HINT: c_int = 8;
pub(super) const VA_SURFACE_ATTRIB_ALIGNMENT_SIZE: c_int = 10;
pub(super) const VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER: i32 = 0x2;
pub(super) const VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT: i32 = 0x20;
/// `vaExportSurfaceHandle`'s memory type and flags (`va.h`).
pub(super) const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
pub(super) const VA_EXPORT_SURFACE_READ_WRITE: u32 = 0x3;
pub(super) const VA_EXPORT_SURFACE_SEPARATE_LAYERS: u32 = 0x4;
pub(super) const VA_SURFACE_ATTRIB_SETTABLE: u32 = 2;
pub(super) const VA_GENERIC_VALUE_TYPE_INTEGER: c_int = 1;

pub(super) const VA_PICTURE_H264_INVALID: u32 = 0x1;
pub(super) const VA_PICTURE_H264_SHORT_TERM_REFERENCE: u32 = 0x8;
pub(super) const VA_PICTURE_HEVC_INVALID: u32 = 0x1;
pub(super) const VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE: u32 = 0x10;

pub(super) const VA_INVALID_ID: u32 = 0xffff_ffff;
pub(super) const VA_INVALID_SURFACE: VASurfaceID = 0xffff_ffff;
pub(super) const VA_PROGRESSIVE: c_int = 0x1;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAConfigAttrib {
    pub type_: c_int,
    pub value: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) union VAGenericValueUnion {
    pub i: i32,
    pub f: f32,
    pub p: *mut c_void,
    pub fn_: Option<unsafe extern "C" fn()>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VAGenericValue {
    pub type_: c_int,
    pub value: VAGenericValueUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VASurfaceAttrib {
    pub type_: c_int,
    pub flags: u32,
    pub value: VAGenericValue,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAImageFormat {
    pub fourcc: u32,
    pub byte_order: u32,
    pub bits_per_pixel: u32,
    pub depth: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub alpha_mask: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAImage {
    pub image_id: VAImageID,
    pub format: VAImageFormat,
    pub buf: VABufferID,
    pub width: u16,
    pub height: u16,
    pub data_size: u32,
    pub num_planes: u32,
    pub pitches: [u32; 3],
    pub offsets: [u32; 3],
    pub num_palette_entries: i32,
    pub entry_bytes: i32,
    pub component_order: [i8; 4],
    pub va_reserved: [u32; 4],
}

/// One DRM object of an exported surface.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct VADRMPRIMEObject {
    pub fd: c_int,
    pub size: u32,
    pub drm_format_modifier: u64,
}

/// One layer of an exported surface: a DRM format, and where each of its
/// planes is.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct VADRMPRIMELayer {
    pub drm_format: u32,
    pub num_planes: u32,
    pub object_index: [u32; 4],
    pub offset: [u32; 4],
    pub pitch: [u32; 4],
}

/// `VADRMPRIMESurfaceDescriptor` (`va_drmcommon.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct VADRMPRIMESurfaceDescriptor {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub num_objects: u32,
    pub objects: [VADRMPRIMEObject; 4],
    pub num_layers: u32,
    pub layers: [VADRMPRIMELayer; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VACodedBufferSegment {
    pub size: u32,
    pub bit_offset: u32,
    pub status: u32,
    pub reserved: u32,
    pub buf: *mut c_void,
    pub next: *mut c_void,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAPictureH264 {
    pub picture_id: VASurfaceID,
    pub frame_idx: u32,
    pub flags: u32,
    pub TopFieldOrderCnt: i32,
    pub BottomFieldOrderCnt: i32,
    pub va_reserved: [u32; 4],
}

impl VAPictureH264 {
    pub(super) const INVALID: Self = Self {
        picture_id: VA_INVALID_SURFACE,
        frame_idx: 0,
        flags: VA_PICTURE_H264_INVALID,
        TopFieldOrderCnt: 0,
        BottomFieldOrderCnt: 0,
        va_reserved: [0; 4],
    };
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAPictureHEVC {
    pub picture_id: VASurfaceID,
    pub pic_order_cnt: i32,
    pub flags: u32,
    pub va_reserved: [u32; 4],
}

impl VAPictureHEVC {
    pub(super) const INVALID: Self = Self {
        picture_id: VA_INVALID_SURFACE,
        pic_order_cnt: 0,
        flags: VA_PICTURE_HEVC_INVALID,
        va_reserved: [0; 4],
    };
}

/// `seq_fields` of [`VAEncSequenceParameterBufferH264`], by bit.
pub(super) mod h264_seq {
    pub(in super::super) const CHROMA_FORMAT_IDC: u32 = 0;
    pub(in super::super) const FRAME_MBS_ONLY: u32 = 2;
    pub(in super::super) const DIRECT_8X8_INFERENCE: u32 = 5;
    pub(in super::super) const LOG2_MAX_FRAME_NUM_MINUS4: u32 = 6;
    pub(in super::super) const PIC_ORDER_CNT_TYPE: u32 = 10;
}

/// `vui_fields` of [`VAEncSequenceParameterBufferH264`], by bit.
pub(super) mod h264_vui {
    pub(in super::super) const BITSTREAM_RESTRICTION: u32 = 2;
    pub(in super::super) const LOG2_MAX_MV_LENGTH_HORIZONTAL: u32 = 3;
    pub(in super::super) const LOG2_MAX_MV_LENGTH_VERTICAL: u32 = 8;
    pub(in super::super) const MOTION_VECTORS_OVER_PIC_BOUNDARIES: u32 = 15;
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncSequenceParameterBufferH264 {
    pub seq_parameter_set_id: u8,
    pub level_idc: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub max_num_ref_frames: u32,
    pub picture_width_in_mbs: u16,
    pub picture_height_in_mbs: u16,
    pub seq_fields: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: [i32; 256],
    pub frame_cropping_flag: u8,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub va_reserved: [u32; 4],
}

/// `pic_fields` of [`VAEncPictureParameterBufferH264`], by bit.
pub(super) mod h264_pic {
    pub(in super::super) const IDR_PIC: u32 = 0;
    /// Two bits.
    pub(in super::super) const REFERENCE_PIC: u32 = 1;
    pub(in super::super) const ENTROPY_CODING_MODE: u32 = 3;
    pub(in super::super) const TRANSFORM_8X8_MODE: u32 = 8;
    pub(in super::super) const DEBLOCKING_FILTER_CONTROL_PRESENT: u32 = 9;
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncPictureParameterBufferH264 {
    pub CurrPic: VAPictureH264,
    pub ReferenceFrames: [VAPictureH264; 16],
    pub coded_buf: VABufferID,
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub last_picture: u8,
    pub frame_num: u16,
    pub pic_init_qp: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub pic_fields: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncSliceParameterBufferH264 {
    pub macroblock_address: u32,
    pub num_macroblocks: u32,
    pub macroblock_info: VABufferID,
    pub slice_type: u8,
    pub pic_parameter_set_id: u8,
    pub idr_pic_id: u16,
    pub pic_order_cnt_lsb: u16,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_active_override_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub RefPicList0: [VAPictureH264; 32],
    pub RefPicList1: [VAPictureH264; 32],
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub luma_weight_l0_flag: u8,
    pub luma_weight_l0: [i16; 32],
    pub luma_offset_l0: [i16; 32],
    pub chroma_weight_l0_flag: u8,
    pub chroma_weight_l0: [[i16; 2]; 32],
    pub chroma_offset_l0: [[i16; 2]; 32],
    pub luma_weight_l1_flag: u8,
    pub luma_weight_l1: [i16; 32],
    pub luma_offset_l1: [i16; 32],
    pub chroma_weight_l1_flag: u8,
    pub chroma_weight_l1: [[i16; 2]; 32],
    pub chroma_offset_l1: [[i16; 2]; 32],
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    pub va_reserved: [u32; 4],
}

/// `seq_fields` of [`VAEncSequenceParameterBufferHEVC`], by bit.
pub(super) mod hevc_seq {
    pub(in super::super) const CHROMA_FORMAT_IDC: u32 = 0;
    pub(in super::super) const STRONG_INTRA_SMOOTHING: u32 = 10;
    pub(in super::super) const AMP: u32 = 11;
    pub(in super::super) const SAMPLE_ADAPTIVE_OFFSET: u32 = 12;
    pub(in super::super) const SPS_TEMPORAL_MVP: u32 = 15;
    pub(in super::super) const LOW_DELAY_SEQ: u32 = 16;
}

/// `vui_fields` of [`VAEncSequenceParameterBufferHEVC`], by bit.
pub(super) mod hevc_vui {
    pub(in super::super) const BITSTREAM_RESTRICTION: u32 = 4;
    pub(in super::super) const MOTION_VECTORS_OVER_PIC_BOUNDARIES: u32 = 6;
    pub(in super::super) const RESTRICTED_REF_PIC_LISTS: u32 = 7;
    pub(in super::super) const LOG2_MAX_MV_LENGTH_HORIZONTAL: u32 = 8;
    pub(in super::super) const LOG2_MAX_MV_LENGTH_VERTICAL: u32 = 13;
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncSequenceParameterBufferHEVC {
    pub general_profile_idc: u8,
    pub general_level_idc: u8,
    pub general_tier_flag: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub pic_width_in_luma_samples: u16,
    pub pic_height_in_luma_samples: u16,
    pub seq_fields: u32,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub pcm_sample_bit_depth_luma_minus1: u32,
    pub pcm_sample_bit_depth_chroma_minus1: u32,
    pub log2_min_pcm_luma_coding_block_size_minus3: u32,
    pub log2_max_pcm_luma_coding_block_size_minus3: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub vui_num_units_in_tick: u32,
    pub vui_time_scale: u32,
    pub min_spatial_segmentation_idc: u16,
    pub max_bytes_per_pic_denom: u8,
    pub max_bits_per_min_cu_denom: u8,
    pub scc_fields: u32,
    pub va_reserved: [u32; 7],
}

/// `pic_fields` of [`VAEncPictureParameterBufferHEVC`], by bit.
pub(super) mod hevc_pic {
    pub(in super::super) const IDR_PIC: u32 = 0;
    /// Three bits: 1 for I, 2 for P and 3 for B.
    pub(in super::super) const CODING_TYPE: u32 = 1;
    pub(in super::super) const REFERENCE_PIC: u32 = 4;
    pub(in super::super) const SIGN_DATA_HIDING: u32 = 6;
    pub(in super::super) const CONSTRAINED_INTRA_PRED: u32 = 7;
    pub(in super::super) const TRANSFORM_SKIP: u32 = 8;
    pub(in super::super) const CU_QP_DELTA: u32 = 9;
    pub(in super::super) const LOOP_FILTER_ACROSS_SLICES: u32 = 16;
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncPictureParameterBufferHEVC {
    pub decoded_curr_pic: VAPictureHEVC,
    pub reference_frames: [VAPictureHEVC; 15],
    pub coded_buf: VABufferID,
    pub collocated_ref_pic_index: u8,
    pub last_picture: u8,
    pub pic_init_qp: u8,
    pub diff_cu_qp_delta_depth: u8,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u8; 19],
    pub row_height_minus1: [u8; 21],
    pub log2_parallel_merge_level_minus2: u8,
    pub ctu_max_bitsize_allowed: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub slice_pic_parameter_set_id: u8,
    pub nal_unit_type: u8,
    pub pic_fields: u32,
    pub hierarchical_level_plus1: u8,
    pub va_byte_reserved: u8,
    pub scc_fields: u16,
    pub va_reserved: [u32; 15],
}

/// `slice_fields` of [`VAEncSliceParameterBufferHEVC`], by bit.
pub(super) mod hevc_slice {
    pub(in super::super) const LAST_SLICE_OF_PIC: u32 = 0;
    pub(in super::super) const SLICE_TEMPORAL_MVP: u32 = 4;
    pub(in super::super) const SLICE_SAO_LUMA: u32 = 5;
    pub(in super::super) const SLICE_SAO_CHROMA: u32 = 6;
    pub(in super::super) const LOOP_FILTER_ACROSS_SLICES: u32 = 12;
    pub(in super::super) const COLLOCATED_FROM_L0: u32 = 13;
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncSliceParameterBufferHEVC {
    pub slice_segment_address: u32,
    pub num_ctu_in_slice: u32,
    pub slice_type: u8,
    pub slice_pic_parameter_set_id: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub ref_pic_list0: [VAPictureHEVC; 15],
    pub ref_pic_list1: [VAPictureHEVC; 15],
    pub luma_log2_weight_denom: u8,
    pub delta_chroma_log2_weight_denom: i8,
    pub delta_luma_weight_l0: [i8; 15],
    pub luma_offset_l0: [i8; 15],
    pub delta_chroma_weight_l0: [[i8; 2]; 15],
    pub chroma_offset_l0: [[i8; 2]; 15],
    pub delta_luma_weight_l1: [i8; 15],
    pub luma_offset_l1: [i8; 15],
    pub delta_chroma_weight_l1: [[i8; 2]; 15],
    pub chroma_offset_l1: [[i8; 2]; 15],
    pub max_num_merge_cand: u8,
    pub slice_qp_delta: i8,
    pub slice_cb_qp_offset: i8,
    pub slice_cr_qp_offset: i8,
    pub slice_beta_offset_div2: i8,
    pub slice_tc_offset_div2: i8,
    pub slice_fields: u32,
    pub pred_weight_table_bit_offset: u32,
    pub pred_weight_table_bit_length: u32,
    pub va_reserved: [u32; 6],
}

/// A `VAEncMiscParameterBuffer`: the parameter's type, then the parameter.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncMiscParameter<T> {
    pub type_: u32,
    pub data: T,
}

/// `rc_flags` of [`VAEncMiscParameterRateControl`], by bit.
pub(super) const RATE_CONTROL_DISABLE_FRAME_SKIP: u32 = 1;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncMiscParameterRateControl {
    pub bits_per_second: u32,
    pub target_percentage: u32,
    pub window_size: u32,
    pub initial_qp: u32,
    pub min_qp: u32,
    pub basic_unit_size: u32,
    pub rc_flags: u32,
    pub ICQ_quality_factor: u32,
    pub max_qp: u32,
    pub quality_factor: u32,
    pub target_frame_size: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncMiscParameterFrameRate {
    pub framerate: u32,
    pub framerate_flags: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncMiscParameterHRD {
    pub initial_buffer_fullness: u32,
    pub buffer_size: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct VAEncPackedHeaderParameterBuffer {
    pub type_: u32,
    pub bit_length: u32,
    pub has_emulation_bytes: u8,
    pub va_reserved: [u32; 4],
}

/// A structure of integers, raw pointers and unions of them, all of which
/// are valid as zero bits, zeroed.
pub(super) fn zeroed<T: Copy>() -> T {
    // SAFETY: only used with the plain C structures above, which have no
    // references, enums or other types zero bits would not be valid for.
    unsafe { std::mem::zeroed() }
}

pub(super) type VAMessageCallback = unsafe extern "C" fn(*mut c_void, *const c_char);

pub(super) type VaGetDisplayDrm = unsafe extern "C" fn(c_int) -> VADisplay;
pub(super) type VaInitialize = unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> VAStatus;
pub(super) type VaTerminate = unsafe extern "C" fn(VADisplay) -> VAStatus;
pub(super) type VaErrorStr = unsafe extern "C" fn(VAStatus) -> *const c_char;
pub(super) type VaSetMessageCallback = unsafe extern "C" fn(
    VADisplay,
    Option<VAMessageCallback>,
    *mut c_void,
) -> Option<VAMessageCallback>;
pub(super) type VaQueryVendorString = unsafe extern "C" fn(VADisplay) -> *const c_char;
pub(super) type VaMaxNum = unsafe extern "C" fn(VADisplay) -> c_int;
pub(super) type VaQueryConfigProfiles =
    unsafe extern "C" fn(VADisplay, *mut VAProfile, *mut c_int) -> VAStatus;
pub(super) type VaQueryConfigEntrypoints =
    unsafe extern "C" fn(VADisplay, VAProfile, *mut VAEntrypoint, *mut c_int) -> VAStatus;
pub(super) type VaGetConfigAttributes = unsafe extern "C" fn(
    VADisplay,
    VAProfile,
    VAEntrypoint,
    *mut VAConfigAttrib,
    c_int,
) -> VAStatus;
pub(super) type VaCreateConfig = unsafe extern "C" fn(
    VADisplay,
    VAProfile,
    VAEntrypoint,
    *mut VAConfigAttrib,
    c_int,
    *mut VAConfigID,
) -> VAStatus;
pub(super) type VaDestroyConfig = unsafe extern "C" fn(VADisplay, VAConfigID) -> VAStatus;
pub(super) type VaQuerySurfaceAttributes =
    unsafe extern "C" fn(VADisplay, VAConfigID, *mut VASurfaceAttrib, *mut c_uint) -> VAStatus;
pub(super) type VaCreateSurfaces = unsafe extern "C" fn(
    VADisplay,
    c_uint,
    c_uint,
    c_uint,
    *mut VASurfaceID,
    c_uint,
    *mut VASurfaceAttrib,
    c_uint,
) -> VAStatus;
pub(super) type VaDestroySurfaces =
    unsafe extern "C" fn(VADisplay, *mut VASurfaceID, c_int) -> VAStatus;
pub(super) type VaCreateContext = unsafe extern "C" fn(
    VADisplay,
    VAConfigID,
    c_int,
    c_int,
    c_int,
    *mut VASurfaceID,
    c_int,
    *mut VAContextID,
) -> VAStatus;
pub(super) type VaDestroyContext = unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus;
pub(super) type VaCreateBuffer = unsafe extern "C" fn(
    VADisplay,
    VAContextID,
    c_int,
    c_uint,
    c_uint,
    *mut c_void,
    *mut VABufferID,
) -> VAStatus;
pub(super) type VaDestroyBuffer = unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus;
pub(super) type VaMapBuffer =
    unsafe extern "C" fn(VADisplay, VABufferID, *mut *mut c_void) -> VAStatus;
pub(super) type VaUnmapBuffer = unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus;
pub(super) type VaBeginPicture =
    unsafe extern "C" fn(VADisplay, VAContextID, VASurfaceID) -> VAStatus;
pub(super) type VaRenderPicture =
    unsafe extern "C" fn(VADisplay, VAContextID, *mut VABufferID, c_int) -> VAStatus;
pub(super) type VaEndPicture = unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus;
pub(super) type VaSyncSurface = unsafe extern "C" fn(VADisplay, VASurfaceID) -> VAStatus;
pub(super) type VaDeriveImage =
    unsafe extern "C" fn(VADisplay, VASurfaceID, *mut VAImage) -> VAStatus;
pub(super) type VaCreateImage =
    unsafe extern "C" fn(VADisplay, *mut VAImageFormat, c_int, c_int, *mut VAImage) -> VAStatus;
pub(super) type VaDestroyImage = unsafe extern "C" fn(VADisplay, VAImageID) -> VAStatus;
pub(super) type VaGetImage = unsafe extern "C" fn(
    VADisplay,
    VASurfaceID,
    c_int,
    c_int,
    c_uint,
    c_uint,
    VAImageID,
) -> VAStatus;
pub(super) type VaExportSurfaceHandle =
    unsafe extern "C" fn(VADisplay, VASurfaceID, u32, u32, *mut c_void) -> VAStatus;
pub(super) type VaPutImage = unsafe extern "C" fn(
    VADisplay,
    VASurfaceID,
    VAImageID,
    c_int,
    c_int,
    c_uint,
    c_uint,
    c_int,
    c_int,
    c_uint,
    c_uint,
) -> VAStatus;

// Measured with libva 2.23's headers on x86-64; the layouts are the same on
// 64-bit Arm.
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<VAPictureH264>() == 36);
    assert!(size_of::<VAPictureHEVC>() == 28);
    assert!(size_of::<VAConfigAttrib>() == 8);
    assert!(size_of::<VAImageFormat>() == 48);
    assert!(size_of::<VAImage>() == 120);
    assert!(offset_of!(VAImage, buf) == 52);
    assert!(offset_of!(VAImage, width) == 56);
    assert!(offset_of!(VAImage, data_size) == 60);
    assert!(offset_of!(VAImage, pitches) == 68);
    assert!(offset_of!(VAImage, offsets) == 80);
    assert!(size_of::<VACodedBufferSegment>() == 48);
    assert!(offset_of!(VACodedBufferSegment, buf) == 16);
    assert!(offset_of!(VACodedBufferSegment, next) == 24);
    assert!(size_of::<VAGenericValue>() == 16);
    assert!(offset_of!(VAGenericValue, value) == 8);
    assert!(size_of::<VASurfaceAttrib>() == 24);
    assert!(size_of::<VADRMPRIMEObject>() == 16);
    assert!(size_of::<VADRMPRIMELayer>() == 56);
    assert!(size_of::<VADRMPRIMESurfaceDescriptor>() == 312);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, objects) == 16);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, num_layers) == 80);
    assert!(offset_of!(VADRMPRIMESurfaceDescriptor, layers) == 84);
    assert!(offset_of!(VASurfaceAttrib, value) == 8);

    assert!(size_of::<VAEncSequenceParameterBufferH264>() == 1132);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, intra_period) == 4);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, picture_width_in_mbs) == 24);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, seq_fields) == 28);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, bit_depth_luma_minus8) == 32);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, offset_for_non_ref_pic) == 36);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, frame_cropping_flag) == 1068);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, frame_crop_left_offset) == 1072);
    assert!(
        offset_of!(
            VAEncSequenceParameterBufferH264,
            vui_parameters_present_flag
        ) == 1088
    );
    assert!(offset_of!(VAEncSequenceParameterBufferH264, vui_fields) == 1092);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, aspect_ratio_idc) == 1096);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, sar_width) == 1100);
    assert!(offset_of!(VAEncSequenceParameterBufferH264, time_scale) == 1112);

    assert!(size_of::<VAEncPictureParameterBufferH264>() == 648);
    assert!(offset_of!(VAEncPictureParameterBufferH264, coded_buf) == 612);
    assert!(offset_of!(VAEncPictureParameterBufferH264, pic_parameter_set_id) == 616);
    assert!(offset_of!(VAEncPictureParameterBufferH264, frame_num) == 620);
    assert!(offset_of!(VAEncPictureParameterBufferH264, pic_init_qp) == 622);
    assert!(offset_of!(VAEncPictureParameterBufferH264, pic_fields) == 628);

    assert!(size_of::<VAEncSliceParameterBufferH264>() == 3140);
    assert!(offset_of!(VAEncSliceParameterBufferH264, macroblock_info) == 8);
    assert!(offset_of!(VAEncSliceParameterBufferH264, slice_type) == 12);
    assert!(offset_of!(VAEncSliceParameterBufferH264, idr_pic_id) == 14);
    assert!(offset_of!(VAEncSliceParameterBufferH264, delta_pic_order_cnt_bottom) == 20);
    assert!(offset_of!(VAEncSliceParameterBufferH264, direct_spatial_mv_pred_flag) == 32);
    assert!(offset_of!(VAEncSliceParameterBufferH264, RefPicList0) == 36);
    assert!(offset_of!(VAEncSliceParameterBufferH264, luma_log2_weight_denom) == 2340);
    assert!(offset_of!(VAEncSliceParameterBufferH264, luma_weight_l0) == 2344);
    assert!(offset_of!(VAEncSliceParameterBufferH264, chroma_weight_l0_flag) == 2472);
    assert!(offset_of!(VAEncSliceParameterBufferH264, chroma_weight_l0) == 2474);
    assert!(offset_of!(VAEncSliceParameterBufferH264, luma_weight_l1_flag) == 2730);
    assert!(offset_of!(VAEncSliceParameterBufferH264, cabac_init_idc) == 3118);
    assert!(offset_of!(VAEncSliceParameterBufferH264, va_reserved) == 3124);

    assert!(size_of::<VAEncSequenceParameterBufferHEVC>() == 116);
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, intra_period) == 4);
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, pic_width_in_luma_samples) == 20);
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, seq_fields) == 24);
    assert!(
        offset_of!(
            VAEncSequenceParameterBufferHEVC,
            log2_min_luma_coding_block_size_minus3
        ) == 28
    );
    assert!(
        offset_of!(
            VAEncSequenceParameterBufferHEVC,
            pcm_sample_bit_depth_luma_minus1
        ) == 36
    );
    assert!(
        offset_of!(
            VAEncSequenceParameterBufferHEVC,
            vui_parameters_present_flag
        ) == 52
    );
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, vui_fields) == 56);
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, aspect_ratio_idc) == 60);
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, sar_width) == 64);
    assert!(
        offset_of!(
            VAEncSequenceParameterBufferHEVC,
            min_spatial_segmentation_idc
        ) == 80
    );
    assert!(offset_of!(VAEncSequenceParameterBufferHEVC, scc_fields) == 84);

    assert!(size_of::<VAEncPictureParameterBufferHEVC>() == 576);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, reference_frames) == 28);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, coded_buf) == 448);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, collocated_ref_pic_index) == 452);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, column_width_minus1) == 460);
    assert!(
        offset_of!(
            VAEncPictureParameterBufferHEVC,
            log2_parallel_merge_level_minus2
        ) == 500
    );
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, nal_unit_type) == 505);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, pic_fields) == 508);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, hierarchical_level_plus1) == 512);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, scc_fields) == 514);
    assert!(offset_of!(VAEncPictureParameterBufferHEVC, va_reserved) == 516);

    assert!(size_of::<VAEncSliceParameterBufferHEVC>() == 1076);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, slice_type) == 8);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, ref_pic_list0) == 12);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, ref_pic_list1) == 432);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, luma_log2_weight_denom) == 852);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, max_num_merge_cand) == 1034);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, slice_fields) == 1040);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, pred_weight_table_bit_offset) == 1044);
    assert!(offset_of!(VAEncSliceParameterBufferHEVC, va_reserved) == 1052);

    assert!(size_of::<VAEncMiscParameterRateControl>() == 60);
    assert!(offset_of!(VAEncMiscParameterRateControl, rc_flags) == 24);
    assert!(offset_of!(VAEncMiscParameterRateControl, max_qp) == 32);
    assert!(size_of::<VAEncMiscParameterFrameRate>() == 24);
    assert!(size_of::<VAEncMiscParameterHRD>() == 24);
    assert!(size_of::<VAEncPackedHeaderParameterBuffer>() == 28);
    assert!(offset_of!(VAEncPackedHeaderParameterBuffer, has_emulation_bytes) == 8);
    // A misc parameter follows its type, with nothing between.
    assert!(offset_of!(VAEncMiscParameter<VAEncMiscParameterRateControl>, data) == 4);
};
