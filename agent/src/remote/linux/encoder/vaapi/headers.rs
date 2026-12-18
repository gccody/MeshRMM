//! The H.264 and H.265 headers the VA-API encoder writes itself, as packed
//! headers: VA-API's sequence parameters have no field for the colour
//! description, so a driver writing its own would not say the stream is
//! BT.709, which the pictures are converted with and the viewers assume.
//!
//! The streams are those the other platforms' encoders make for remote
//! desktop: progressive 8-bit 4:2:0, one reference picture, no reordering
//! (each picture refers only to the one before it, and the VUI says so, so
//! decoders output each picture as soon as it decodes), and keyframes only
//! when the viewer asks.
//!
//! The VA-API parameters for each header are filled in from the same
//! stream description, in `vaapi.rs`, so the two agree.

/// Bits written most significant first, as H.264 and H.265 syntax is.
#[derive(Debug, Default, Clone)]
pub(super) struct Bits {
    bytes: Vec<u8>,
    /// Bits used in the last byte; 0 when the writer is byte-aligned.
    used: u32,
}

impl Bits {
    pub(super) fn flag(&mut self, set: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if set {
            *self.bytes.last_mut().expect("a byte was just pushed") |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) % 8;
    }

    /// `value`'s low `count` bits, an unsigned fixed-length field, `u(n)`.
    pub(super) fn bits(&mut self, count: u32, value: u64) {
        for bit in (0..count).rev() {
            self.flag((value >> bit) & 1 == 1);
        }
    }

    /// An unsigned Exp-Golomb code, `ue(v)`.
    pub(super) fn ue(&mut self, value: u32) {
        let coded = u64::from(value) + 1;
        let length = 64 - coded.leading_zeros();
        self.bits(length - 1, 0);
        self.bits(length, coded);
    }

    /// A signed Exp-Golomb code, `se(v)`.
    pub(super) fn se(&mut self, value: i32) {
        let magnitude = u64::from(value.unsigned_abs());
        let mapped = if value > 0 {
            2 * magnitude - 1
        } else {
            2 * magnitude
        };
        self.ue(u32::try_from(mapped).unwrap_or(u32::MAX));
    }

    /// `rbsp_trailing_bits()`, and H.265's `byte_alignment()`: a one, then
    /// zeros to the end of the byte.
    pub(super) fn trailing(&mut self) {
        self.flag(true);
        while self.used != 0 {
            self.flag(false);
        }
    }

    /// Whole bytes, at a byte boundary.
    #[cfg(test)]
    pub(super) fn bytes(&mut self, bytes: &[u8]) {
        assert!(self.aligned(), "bytes are written at a byte boundary");
        self.bytes.extend_from_slice(bytes);
    }

    #[cfg(test)]
    pub(super) fn aligned(&self) -> bool {
        self.used == 0
    }

    #[cfg(test)]
    pub(super) fn bit_length(&self) -> usize {
        match self.used {
            0 => self.bytes.len() * 8,
            used => (self.bytes.len() - 1) * 8 + used as usize,
        }
    }
}

/// NAL units in Annex B form, with start codes and emulation prevention
/// bytes, as a packed header gives them to the driver. Only the last may end
/// before a byte boundary: a slice header the driver goes on writing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Packed {
    pub data: Vec<u8>,
    pub bits: u32,
}

impl Packed {
    /// The NAL unit with `header` and the payload in `rbsp`.
    pub(super) fn nal(header: &[u8], rbsp: &Bits) -> Self {
        let mut data = vec![0, 0, 0, 1];
        data.extend_from_slice(header);
        let mut zeros = 0;
        for &byte in &rbsp.bytes {
            if zeros >= 2 && byte <= 3 {
                data.push(3);
                zeros = 0;
            }
            data.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        let padding = (8 - rbsp.used) % 8;
        let bits = u32::try_from(data.len() * 8).unwrap_or(u32::MAX) - padding;
        Self { data, bits }
    }

    /// `self` followed by `next`; `self` must end at a byte boundary.
    pub(super) fn then(mut self, next: Self) -> Self {
        debug_assert_eq!(self.bits % 8, 0, "only the last NAL unit may be unaligned");
        self.data.extend_from_slice(&next.data);
        self.bits += next.bits;
        self
    }
}

/// The video signal both codecs' VUI gives: unspecified video format,
/// limited range, and BT.709 primaries, transfer and matrix.
fn video_signal(bits: &mut Bits) {
    // video_signal_type_present_flag, video_format (5: unspecified),
    // video_full_range_flag, colour_description_present_flag.
    bits.flag(true);
    bits.bits(3, 5);
    bits.flag(false);
    bits.flag(true);
    // colour_primaries, transfer_characteristics, matrix_coefficients.
    for _ in 0..3 {
        bits.bits(8, BT709);
    }
}

const BT709: u64 = 1;

/// The longest motion vectors either codec's VUI allows, in log2 of
/// quarter samples.
pub(super) const LOG2_MAX_MV_LENGTH: u32 = 15;

/// Bits of H.264's `frame_num`, which counts reference pictures from the
/// last IDR and wraps.
pub(super) const H264_LOG2_MAX_FRAME_NUM: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum H264Profile {
    ConstrainedBaseline,
    Main,
    High,
}

impl H264Profile {
    pub(super) fn idc(self) -> u8 {
        match self {
            Self::ConstrainedBaseline => 66,
            Self::Main => 77,
            Self::High => 100,
        }
    }
}

/// An H.264 stream: its profile, level and picture size, and the tools it
/// uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct H264Stream {
    pub profile: H264Profile,
    pub level_idc: u8,
    /// The picture's size; even, and cropped from whole macroblocks.
    pub width: u32,
    pub height: u32,
    /// CABAC, which Main and High allow, or CAVLC.
    pub cabac: bool,
}

/// One picture's slice: an IDR, or a P picture referring to the picture
/// before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct H264Slice {
    pub idr: bool,
    /// The picture's `frame_num`, wrapped to [`H264_LOG2_MAX_FRAME_NUM`]
    /// bits; 0 for an IDR.
    pub frame_num: u32,
    /// Which IDR this is, for an IDR; consecutive IDRs differ.
    pub idr_pic_id: u16,
}

/// `nal_ref_idc` 3 for every NAL unit, all of which are referenced.
const H264_SPS: u8 = 0x67;
const H264_PPS: u8 = 0x68;
const H264_IDR_SLICE: u8 = 0x65;
const H264_SLICE: u8 = 0x61;

/// H.264 slice types, without the "every slice alike" offset of 5.
pub(super) const H264_SLICE_P: u8 = 0;
pub(super) const H264_SLICE_I: u8 = 2;

impl H264Stream {
    pub(super) fn new(
        profile: H264Profile,
        width: u32,
        height: u32,
        frames_per_second: u32,
        bits_per_second: u32,
    ) -> Self {
        let mut stream = Self {
            profile,
            level_idc: 0,
            width,
            height,
            cabac: profile != H264Profile::ConstrainedBaseline,
        };
        stream.level_idc = h264_level(
            stream.width_in_mbs(),
            stream.height_in_mbs(),
            frames_per_second,
            bits_per_second,
            profile == H264Profile::High,
        );
        stream
    }

    pub(super) fn width_in_mbs(&self) -> u32 {
        self.width.div_ceil(16)
    }

    pub(super) fn height_in_mbs(&self) -> u32 {
        self.height.div_ceil(16)
    }

    /// How much the decoder crops from the right and the bottom of the
    /// macroblocks, in 4:2:0's crop units of two samples.
    pub(super) fn crop(&self) -> (u32, u32) {
        (
            (self.width_in_mbs() * 16 - self.width) / 2,
            (self.height_in_mbs() * 16 - self.height) / 2,
        )
    }

    /// High's 8x8 transform, which suits text.
    pub(super) fn transform_8x8(&self) -> bool {
        self.profile == H264Profile::High
    }

    /// The constraint flags and the two reserved bits after `profile_idc`.
    fn constraints(&self) -> u64 {
        match self.profile {
            // constraint_set0_flag and constraint_set1_flag: it is also
            // Main.
            H264Profile::ConstrainedBaseline => 0b1100_0000,
            H264Profile::Main => 0b0100_0000,
            H264Profile::High => 0,
        }
    }

    pub(super) fn sps(&self) -> Packed {
        let mut bits = Bits::default();
        bits.bits(8, u64::from(self.profile.idc()));
        bits.bits(8, self.constraints());
        bits.bits(8, u64::from(self.level_idc));
        // seq_parameter_set_id
        bits.ue(0);
        if self.profile == H264Profile::High {
            // chroma_format_idc 4:2:0, 8-bit luma and chroma, no lossless
            // bypass and no scaling matrices.
            bits.ue(1);
            bits.ue(0);
            bits.ue(0);
            bits.flag(false);
            bits.flag(false);
        }
        bits.ue(H264_LOG2_MAX_FRAME_NUM - 4);
        // pic_order_cnt_type 2: order is decoding order.
        bits.ue(2);
        // max_num_ref_frames, gaps_in_frame_num_value_allowed_flag
        bits.ue(1);
        bits.flag(false);
        bits.ue(self.width_in_mbs() - 1);
        bits.ue(self.height_in_mbs() - 1);
        // frame_mbs_only_flag, direct_8x8_inference_flag
        bits.flag(true);
        bits.flag(true);
        let (right, bottom) = self.crop();
        let cropped = right > 0 || bottom > 0;
        bits.flag(cropped);
        if cropped {
            bits.ue(0);
            bits.ue(right);
            bits.ue(0);
            bits.ue(bottom);
        }
        // vui_parameters_present_flag
        bits.flag(true);
        // aspect_ratio_info_present_flag, overscan_info_present_flag
        bits.flag(false);
        bits.flag(false);
        video_signal(&mut bits);
        // chroma_loc_info_present_flag, timing_info_present_flag,
        // nal_hrd_parameters_present_flag, vcl_hrd_parameters_present_flag,
        // pic_struct_present_flag
        for _ in 0..5 {
            bits.flag(false);
        }
        // bitstream_restriction_flag, motion_vectors_over_pic_boundaries_flag,
        // max_bytes_per_pic_denom, max_bits_per_mb_denom, the motion vector
        // lengths; then no reordering and one picture to keep.
        bits.flag(true);
        bits.flag(true);
        bits.ue(0);
        bits.ue(0);
        bits.ue(LOG2_MAX_MV_LENGTH);
        bits.ue(LOG2_MAX_MV_LENGTH);
        bits.ue(0);
        bits.ue(1);
        bits.trailing();
        Packed::nal(&[H264_SPS], &bits)
    }

    pub(super) fn pps(&self) -> Packed {
        let mut bits = Bits::default();
        // pic_parameter_set_id, seq_parameter_set_id
        bits.ue(0);
        bits.ue(0);
        bits.flag(self.cabac);
        // bottom_field_pic_order_in_frame_present_flag, num_slice_groups_minus1
        bits.flag(false);
        bits.ue(0);
        // num_ref_idx_l0_default_active_minus1, ..._l1_...
        bits.ue(0);
        bits.ue(0);
        // weighted_pred_flag, weighted_bipred_idc
        bits.flag(false);
        bits.bits(2, 0);
        // pic_init_qp_minus26, pic_init_qs_minus26, chroma_qp_index_offset
        bits.se(i32::from(H264_PIC_INIT_QP) - 26);
        bits.se(0);
        bits.se(0);
        // deblocking_filter_control_present_flag, constrained_intra_pred_flag,
        // redundant_pic_cnt_present_flag
        bits.flag(true);
        bits.flag(false);
        bits.flag(false);
        if self.profile == H264Profile::High {
            bits.flag(self.transform_8x8());
            // pic_scaling_matrix_present_flag, second_chroma_qp_index_offset
            bits.flag(false);
            bits.se(0);
        }
        bits.trailing();
        Packed::nal(&[H264_PPS], &bits)
    }

    /// The parameter sets a keyframe starts with.
    pub(super) fn parameter_sets(&self) -> Packed {
        self.sps().then(self.pps())
    }

    /// The slice header, up to where the slice data starts.
    pub(super) fn slice_header_bits(&self, slice: &H264Slice) -> Bits {
        let mut bits = Bits::default();
        // first_mb_in_slice
        bits.ue(0);
        bits.ue(u32::from(if slice.idr {
            H264_SLICE_I
        } else {
            H264_SLICE_P
        }));
        // pic_parameter_set_id
        bits.ue(0);
        bits.bits(H264_LOG2_MAX_FRAME_NUM, u64::from(slice.frame_num));
        if slice.idr {
            bits.ue(u32::from(slice.idr_pic_id));
        } else {
            // num_ref_idx_active_override_flag,
            // ref_pic_list_modification_flag_l0
            bits.flag(false);
            bits.flag(false);
        }
        // dec_ref_pic_marking(): for an IDR, no_output_of_prior_pics_flag
        // and long_term_reference_flag; otherwise
        // adaptive_ref_pic_marking_mode_flag.
        bits.flag(false);
        if slice.idr {
            bits.flag(false);
        }
        if self.cabac && !slice.idr {
            // cabac_init_idc
            bits.ue(0);
        }
        // slice_qp_delta; the driver's rate control sets each
        // macroblock's.
        bits.se(0);
        // disable_deblocking_filter_idc, slice_alpha_c0_offset_div2,
        // slice_beta_offset_div2
        bits.ue(0);
        bits.se(0);
        bits.se(0);
        bits
    }

    pub(super) fn slice_header(&self, slice: &H264Slice) -> Packed {
        let header = if slice.idr {
            H264_IDR_SLICE
        } else {
            H264_SLICE
        };
        Packed::nal(&[header], &self.slice_header_bits(slice))
    }
}

/// The quantizer the PPS starts slices at; rate control moves it.
pub(super) const H264_PIC_INIT_QP: u8 = 26;

/// The lowest level that takes the stream, from H.264's Table A-1: its
/// macroblocks a frame and a second, its picture's sides, and its bitrate,
/// which High allows a quarter more of.
fn h264_level(
    width_mbs: u32,
    height_mbs: u32,
    frames_per_second: u32,
    bits_per_second: u32,
    high: bool,
) -> u8 {
    // level_idc, MaxMBPS, MaxFS, MaxBR in 1000 bits a second.
    const LEVELS: [(u8, u64, u64, u64); 19] = [
        (10, 1_485, 99, 64),
        (11, 3_000, 396, 192),
        (12, 6_000, 396, 384),
        (13, 11_880, 396, 768),
        (20, 11_880, 396, 2_000),
        (21, 19_800, 792, 4_000),
        (22, 20_250, 1_620, 4_000),
        (30, 40_500, 1_620, 10_000),
        (31, 108_000, 3_600, 14_000),
        (32, 216_000, 5_120, 20_000),
        (40, 245_760, 8_192, 20_000),
        (41, 245_760, 8_192, 50_000),
        (42, 522_240, 8_704, 50_000),
        (50, 589_824, 22_080, 135_000),
        (51, 983_040, 36_864, 240_000),
        (52, 2_073_600, 36_864, 240_000),
        (60, 4_177_920, 139_264, 240_000),
        (61, 8_355_840, 139_264, 480_000),
        (62, 16_711_680, 139_264, 800_000),
    ];
    let (width, height) = (u64::from(width_mbs), u64::from(height_mbs));
    let frame = width * height;
    let rate = frame * u64::from(frames_per_second.max(1));
    let bits = u64::from(bits_per_second);
    let factor = if high { 1_250 } else { 1_000 };
    LEVELS
        .iter()
        .find(|&&(_, max_rate, max_frame, max_bitrate)| {
            frame <= max_frame
                && width * width <= max_frame * 8
                && height * height <= max_frame * 8
                && rate <= max_rate
                && bits <= max_bitrate * factor
        })
        .map_or(62, |&(level, ..)| level)
}

/// Bits of H.265's `slice_pic_order_cnt_lsb`.
pub(super) const HEVC_LOG2_MAX_POC_LSB: u32 = 16;

/// The coding tools an H.265 stream uses: what the driver supports, or
/// requires, of what suits screen content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HevcTools {
    pub amp: bool,
    pub sao: bool,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
    pub sign_data_hiding: bool,
    pub constrained_intra_pred: bool,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    /// `diff_cu_qp_delta_depth`: how far below the coding tree block the
    /// quantizer may change, when it may.
    pub cu_qp_delta_depth: u8,
    pub log2_min_cb: u8,
    pub log2_max_ctb: u8,
    pub log2_min_tb: u8,
    pub log2_max_tb: u8,
    pub max_transform_depth_inter: u8,
    pub max_transform_depth_intra: u8,
}

impl Default for HevcTools {
    /// What a driver that says nothing of its features is asked for, as
    /// ffmpeg asks: asymmetric partitions, 8 to 32 sample coding blocks,
    /// 4 to 32 sample transforms, and a quantizer a coding tree block for
    /// rate control.
    fn default() -> Self {
        Self {
            amp: true,
            sao: false,
            temporal_mvp: false,
            strong_intra_smoothing: false,
            sign_data_hiding: false,
            constrained_intra_pred: false,
            transform_skip: false,
            cu_qp_delta: true,
            cu_qp_delta_depth: 0,
            log2_min_cb: 3,
            log2_max_ctb: 5,
            log2_min_tb: 2,
            log2_max_tb: 5,
            max_transform_depth_inter: 3,
            max_transform_depth_intra: 3,
        }
    }
}

/// An H.265 Main stream: its level, picture and coded sizes, and tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HevcStream {
    /// `general_level_idc`: thirty times the level.
    pub level_idc: u8,
    /// The picture's size; even.
    pub width: u32,
    pub height: u32,
    /// The size coded, a whole number of the smallest coding blocks; the
    /// conformance window crops it to the picture.
    pub coded_width: u32,
    pub coded_height: u32,
    pub tools: HevcTools,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HevcSliceType {
    I,
    P,
    /// A B slice whose lists both hold the picture before: for drivers
    /// that encode no P slices.
    LowDelayB,
}

impl HevcSliceType {
    pub(super) fn code(self) -> u8 {
        match self {
            Self::LowDelayB => 0,
            Self::P => 1,
            Self::I => 2,
        }
    }
}

/// One picture's slice: an IDR, or a picture predicted from the one
/// before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HevcSlice {
    pub kind: HevcSliceType,
    /// The picture's order count, from 0 at the last IDR.
    pub poc: u32,
}

impl HevcSlice {
    pub(super) fn idr(&self) -> bool {
        self.kind == HevcSliceType::I
    }

    pub(super) fn nal_unit_type(&self) -> u8 {
        if self.idr() {
            HEVC_IDR_W_RADL
        } else {
            HEVC_TRAIL_R
        }
    }
}

pub(super) const HEVC_TRAIL_R: u8 = 1;
pub(super) const HEVC_IDR_W_RADL: u8 = 19;
const HEVC_VPS: u8 = 32;
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;

/// The two-byte NAL unit header: layer 0, temporal layer 0.
fn hevc_nal_header(nal_unit_type: u8) -> [u8; 2] {
    [nal_unit_type << 1, 1]
}

/// The quantizer the PPS starts slices at; rate control moves it.
pub(super) const HEVC_PIC_INIT_QP: u8 = 26;

/// How many merge candidates slices use: all five.
pub(super) const HEVC_MAX_MERGE_CANDIDATES: u8 = 5;

impl HevcStream {
    /// The stream for pictures of `width` by `height`, coded as a whole
    /// number of `alignment` (width, height) blocks.
    pub(super) fn new(
        width: u32,
        height: u32,
        alignment: (u32, u32),
        frames_per_second: u32,
        bits_per_second: u32,
        tools: HevcTools,
    ) -> Self {
        let coded_width = width.next_multiple_of(alignment.0);
        let coded_height = height.next_multiple_of(alignment.1);
        Self {
            level_idc: hevc_level(
                coded_width,
                coded_height,
                frames_per_second,
                bits_per_second,
            ),
            width,
            height,
            coded_width,
            coded_height,
            tools,
        }
    }

    /// `profile_tier_level()` for Main, with no sub-layers.
    fn profile_tier_level(&self, bits: &mut Bits) {
        // general_profile_space, general_tier_flag (Main), general_profile_idc
        bits.bits(2, 0);
        bits.flag(false);
        bits.bits(5, 1);
        // general_profile_compatibility_flag: Main, and Main 10, which
        // decodes it.
        bits.bits(32, 0x6000_0000);
        // general_progressive_source_flag, general_interlaced_source_flag,
        // general_non_packed_constraint_flag, general_frame_only_constraint_flag
        bits.flag(true);
        bits.flag(false);
        bits.flag(false);
        bits.flag(true);
        // general_reserved_zero_43bits, general_inbld_flag
        bits.bits(43, 0);
        bits.flag(false);
        bits.bits(8, u64::from(self.level_idc));
    }

    /// `sub_layer_ordering_info`: two pictures kept, the current one and
    /// its reference, and none reordered.
    fn ordering(bits: &mut Bits) {
        // ..._sub_layer_ordering_info_present_flag
        bits.flag(true);
        // max_dec_pic_buffering_minus1, max_num_reorder_pics,
        // max_latency_increase_plus1
        bits.ue(1);
        bits.ue(0);
        bits.ue(0);
    }

    pub(super) fn vps(&self) -> Packed {
        let mut bits = Bits::default();
        // vps_video_parameter_set_id, vps_base_layer_internal_flag,
        // vps_base_layer_available_flag, vps_max_layers_minus1,
        // vps_max_sub_layers_minus1, vps_temporal_id_nesting_flag,
        // vps_reserved_0xffff_16bits
        bits.bits(4, 0);
        bits.flag(true);
        bits.flag(true);
        bits.bits(6, 0);
        bits.bits(3, 0);
        bits.flag(true);
        bits.bits(16, 0xffff);
        self.profile_tier_level(&mut bits);
        Self::ordering(&mut bits);
        // vps_max_layer_id, vps_num_layer_sets_minus1,
        // vps_timing_info_present_flag, vps_extension_flag
        bits.bits(6, 0);
        bits.ue(0);
        bits.flag(false);
        bits.flag(false);
        bits.trailing();
        Packed::nal(&hevc_nal_header(HEVC_VPS), &bits)
    }

    /// How much the conformance window crops from the right and the
    /// bottom, in 4:2:0's units of two samples.
    pub(super) fn crop(&self) -> (u32, u32) {
        (
            (self.coded_width - self.width) / 2,
            (self.coded_height - self.height) / 2,
        )
    }

    pub(super) fn sps(&self) -> Packed {
        let tools = &self.tools;
        let mut bits = Bits::default();
        // sps_video_parameter_set_id, sps_max_sub_layers_minus1,
        // sps_temporal_id_nesting_flag
        bits.bits(4, 0);
        bits.bits(3, 0);
        bits.flag(true);
        self.profile_tier_level(&mut bits);
        // sps_seq_parameter_set_id, chroma_format_idc (4:2:0)
        bits.ue(0);
        bits.ue(1);
        bits.ue(self.coded_width);
        bits.ue(self.coded_height);
        let (right, bottom) = self.crop();
        let cropped = right > 0 || bottom > 0;
        bits.flag(cropped);
        if cropped {
            bits.ue(0);
            bits.ue(right);
            bits.ue(0);
            bits.ue(bottom);
        }
        // bit_depth_luma_minus8, bit_depth_chroma_minus8
        bits.ue(0);
        bits.ue(0);
        bits.ue(HEVC_LOG2_MAX_POC_LSB - 4);
        Self::ordering(&mut bits);
        bits.ue(u32::from(tools.log2_min_cb) - 3);
        bits.ue(u32::from(tools.log2_max_ctb - tools.log2_min_cb));
        bits.ue(u32::from(tools.log2_min_tb) - 2);
        bits.ue(u32::from(tools.log2_max_tb - tools.log2_min_tb));
        bits.ue(u32::from(tools.max_transform_depth_inter));
        bits.ue(u32::from(tools.max_transform_depth_intra));
        // scaling_list_enabled_flag
        bits.flag(false);
        bits.flag(tools.amp);
        bits.flag(tools.sao);
        // pcm_enabled_flag; then num_short_term_ref_pic_sets, as each slice
        // gives its own, and long_term_ref_pics_present_flag.
        bits.flag(false);
        bits.ue(0);
        bits.flag(false);
        bits.flag(tools.temporal_mvp);
        bits.flag(tools.strong_intra_smoothing);
        // vui_parameters_present_flag; aspect_ratio_info_present_flag,
        // overscan_info_present_flag
        bits.flag(true);
        bits.flag(false);
        bits.flag(false);
        video_signal(&mut bits);
        // chroma_loc_info_present_flag, neutral_chroma_indication_flag,
        // field_seq_flag, frame_field_info_present_flag,
        // default_display_window_flag, vui_timing_info_present_flag
        for _ in 0..6 {
            bits.flag(false);
        }
        // bitstream_restriction_flag, tiles_fixed_structure_flag,
        // motion_vectors_over_pic_boundaries_flag,
        // restricted_ref_pic_lists_flag, min_spatial_segmentation_idc,
        // max_bytes_per_pic_denom, max_bits_per_min_cu_denom, and the
        // motion vector lengths.
        bits.flag(true);
        bits.flag(false);
        bits.flag(true);
        bits.flag(true);
        bits.ue(0);
        bits.ue(0);
        bits.ue(0);
        bits.ue(LOG2_MAX_MV_LENGTH);
        bits.ue(LOG2_MAX_MV_LENGTH);
        // sps_extension_present_flag
        bits.flag(false);
        bits.trailing();
        Packed::nal(&hevc_nal_header(HEVC_SPS), &bits)
    }

    pub(super) fn pps(&self) -> Packed {
        let tools = &self.tools;
        let mut bits = Bits::default();
        // pps_pic_parameter_set_id, pps_seq_parameter_set_id,
        // dependent_slice_segments_enabled_flag, output_flag_present_flag,
        // num_extra_slice_header_bits
        bits.ue(0);
        bits.ue(0);
        bits.flag(false);
        bits.flag(false);
        bits.bits(3, 0);
        bits.flag(tools.sign_data_hiding);
        // cabac_init_present_flag, num_ref_idx_l0_default_active_minus1,
        // num_ref_idx_l1_default_active_minus1
        bits.flag(false);
        bits.ue(0);
        bits.ue(0);
        bits.se(i32::from(HEVC_PIC_INIT_QP) - 26);
        bits.flag(tools.constrained_intra_pred);
        bits.flag(tools.transform_skip);
        bits.flag(tools.cu_qp_delta);
        if tools.cu_qp_delta {
            bits.ue(u32::from(tools.cu_qp_delta_depth));
        }
        // pps_cb_qp_offset, pps_cr_qp_offset,
        // pps_slice_chroma_qp_offsets_present_flag, weighted_pred_flag,
        // weighted_bipred_flag, transquant_bypass_enabled_flag,
        // tiles_enabled_flag, entropy_coding_sync_enabled_flag
        bits.se(0);
        bits.se(0);
        for _ in 0..6 {
            bits.flag(false);
        }
        // pps_loop_filter_across_slices_enabled_flag,
        // deblocking_filter_control_present_flag (the deblocking filter on,
        // with no offsets), pps_scaling_list_data_present_flag,
        // lists_modification_present_flag, log2_parallel_merge_level_minus2,
        // slice_segment_header_extension_present_flag,
        // pps_extension_present_flag
        bits.flag(true);
        bits.flag(false);
        bits.flag(false);
        bits.flag(false);
        bits.ue(0);
        bits.flag(false);
        bits.flag(false);
        bits.trailing();
        Packed::nal(&hevc_nal_header(HEVC_PPS), &bits)
    }

    /// The parameter sets a keyframe starts with.
    pub(super) fn parameter_sets(&self) -> Packed {
        self.vps().then(self.sps()).then(self.pps())
    }

    /// Whether a slice's temporal motion vector prediction is on: in every
    /// picture but an IDR, when the stream uses it.
    pub(super) fn slice_temporal_mvp(&self, slice: &HevcSlice) -> bool {
        self.tools.temporal_mvp && !slice.idr()
    }

    pub(super) fn slice_header(&self, slice: &HevcSlice) -> Packed {
        let tools = &self.tools;
        let mut bits = Bits::default();
        // first_slice_segment_in_pic_flag
        bits.flag(true);
        if slice.idr() {
            // no_output_of_prior_pics_flag
            bits.flag(false);
        }
        // slice_pic_parameter_set_id
        bits.ue(0);
        bits.ue(u32::from(slice.kind.code()));
        if !slice.idr() {
            bits.bits(
                HEVC_LOG2_MAX_POC_LSB,
                u64::from(slice.poc) & ((1 << HEVC_LOG2_MAX_POC_LSB) - 1),
            );
            // short_term_ref_pic_set_sps_flag; then st_ref_pic_set(): one
            // picture before this one, one back, used by this one, and none
            // after.
            bits.flag(false);
            bits.ue(1);
            bits.ue(0);
            bits.ue(0);
            bits.flag(true);
            if tools.temporal_mvp {
                bits.flag(self.slice_temporal_mvp(slice));
            }
        }
        if tools.sao {
            // slice_sao_luma_flag, slice_sao_chroma_flag
            bits.flag(true);
            bits.flag(true);
        }
        if !slice.idr() {
            // num_ref_idx_active_override_flag
            bits.flag(false);
            if slice.kind == HevcSliceType::LowDelayB {
                // mvd_l1_zero_flag
                bits.flag(false);
            }
            if self.slice_temporal_mvp(slice) && slice.kind == HevcSliceType::LowDelayB {
                // collocated_from_l0_flag
                bits.flag(true);
            }
            bits.ue(u32::from(5 - HEVC_MAX_MERGE_CANDIDATES));
        }
        // slice_qp_delta; the driver's rate control sets each block's.
        bits.se(0);
        // slice_loop_filter_across_slices_enabled_flag: present, as the
        // deblocking filter is on.
        bits.flag(true);
        bits.trailing();
        Packed::nal(&hevc_nal_header(slice.nal_unit_type()), &bits)
    }
}

/// The lowest Main tier level that takes the stream, from H.265's Tables
/// A.8 and A.9: its luma samples a picture and a second, its picture's
/// sides, and its bitrate.
fn hevc_level(width: u32, height: u32, frames_per_second: u32, bits_per_second: u32) -> u8 {
    // general_level_idc, MaxLumaPs, MaxBR in 1000 bits a second, MaxLumaSr.
    const LEVELS: [(u8, u64, u64, u64); 13] = [
        (30, 36_864, 128, 552_960),
        (60, 122_880, 1_500, 3_686_400),
        (63, 245_760, 3_000, 7_372_800),
        (90, 552_960, 6_000, 16_588_800),
        (93, 983_040, 10_000, 33_177_600),
        (120, 2_228_224, 12_000, 66_846_720),
        (123, 2_228_224, 20_000, 133_693_440),
        (150, 8_912_896, 25_000, 267_386_880),
        (153, 8_912_896, 40_000, 534_773_760),
        (156, 8_912_896, 60_000, 1_069_547_520),
        (180, 35_651_584, 60_000, 1_069_547_520),
        (183, 35_651_584, 120_000, 2_139_095_040),
        (186, 35_651_584, 240_000, 4_278_190_080),
    ];
    let (width, height) = (u64::from(width), u64::from(height));
    let picture = width * height;
    let rate = picture * u64::from(frames_per_second.max(1));
    let bits = u64::from(bits_per_second);
    LEVELS
        .iter()
        .find(|&&(_, max_picture, max_bitrate, max_rate)| {
            picture <= max_picture
                && width * width <= max_picture * 8
                && height * height <= max_picture * 8
                && rate <= max_rate
                && bits <= max_bitrate * 1_000
        })
        .map_or(186, |&(level, ..)| level)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(write: impl FnOnce(&mut Bits)) -> (Vec<u8>, usize) {
        let mut bits = Bits::default();
        write(&mut bits);
        let length = bits.bit_length();
        (bits.bytes, length)
    }

    #[test]
    fn writes_exp_golomb_codes() {
        // 1, 010, 011, 00100, 00111, 0001000
        let (bytes, length) = written(|bits| {
            for value in [0, 1, 2, 3, 6, 7] {
                bits.ue(value);
            }
        });
        assert_eq!(length, 1 + 3 + 3 + 5 + 5 + 7);
        assert_eq!(bytes, [0b1010_0110, 0b0100_0011, 0b1000_1000]);
        // Signed: 0, 1, -1, 2, -2 map to 0, 1, 2, 3, 4.
        let (signed, _) = written(|bits| {
            for value in [0, 1, -1, 2, -2] {
                bits.se(value);
            }
        });
        let (unsigned, _) = written(|bits| {
            for value in 0..5 {
                bits.ue(value);
            }
        });
        assert_eq!(signed, unsigned);
        let (largest, length) = written(|bits| bits.ue(u32::MAX));
        assert_eq!(length, 65);
        assert_eq!(largest[..4], [0, 0, 0, 0]);
    }

    #[test]
    fn prevents_start_code_emulation() {
        let mut bits = Bits::default();
        bits.bits(48, 0x0000_0100_0003);
        bits.bits(24, 0x00_0000);
        let packed = Packed::nal(&[0x67], &bits);
        assert_eq!(
            packed.data,
            [0, 0, 0, 1, 0x67, 0, 0, 3, 1, 0, 0, 3, 3, 0, 0, 3, 0]
        );
        assert_eq!(packed.bits as usize, packed.data.len() * 8);
        // A slice header ends where it ends.
        let mut bits = Bits::default();
        bits.bits(11, 0b101_1000_0011);
        let packed = Packed::nal(&[0x65], &bits);
        assert_eq!(packed.data, [0, 0, 0, 1, 0x65, 0b1011_0000, 0b0110_0000]);
        assert_eq!(packed.bits, 5 * 8 + 11);
        let both = Packed::nal(&[0x67], &Bits::default()).then(packed);
        assert_eq!(both.bits, 5 * 8 + 5 * 8 + 11);
    }

    #[test]
    fn chooses_the_lowest_level_that_takes_the_stream() {
        let h264 = |width: u32, height: u32, rate, bits| {
            H264Stream::new(H264Profile::High, width, height, rate, bits).level_idc
        };
        assert_eq!(h264(1920, 1080, 30, 12_000_000), 40);
        assert_eq!(h264(1920, 1080, 60, 12_000_000), 42);
        assert_eq!(h264(2560, 1440, 60, 12_000_000), 51);
        assert_eq!(h264(3840, 2160, 60, 12_000_000), 52);
        assert_eq!(h264(1280, 720, 30, 1_000_000), 31);
        // Too wide for 3.2, whose frame size its area fits.
        assert_eq!(h264(4096, 256, 30, 4_000_000), 40);
        assert_eq!(h264(8192, 4320, 60, 12_000_000), 61);
        let hevc = |width, height, rate| {
            HevcStream::new(
                width,
                height,
                (16, 16),
                rate,
                12_000_000,
                HevcTools::default(),
            )
            .level_idc
        };
        assert_eq!(hevc(1920, 1080, 30), 120);
        assert_eq!(hevc(1920, 1080, 60), 123);
        assert_eq!(hevc(3840, 2160, 60), 153);
        assert_eq!(hevc(7680, 4320, 60), 183);
    }

    // The tests below have ffmpeg read the headers back. Each passes, and
    // says so, without ffmpeg.

    fn ffmpeg(arguments: &[&str], input: &[u8]) -> Option<std::process::Output> {
        use std::io::Write;
        let mut child = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-nostdin"])
            .args(arguments)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| eprintln!("skipped: no ffmpeg ({error})"))
            .ok()?;
        let mut stdin = child.stdin.take().unwrap();
        let input = input.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        Some(output)
    }

    /// What ffmpeg's `trace_headers` reads from a stream: each syntax
    /// element's name and value.
    fn trace(format: &str, stream: &[u8]) -> Option<Vec<(String, i64)>> {
        let output = ffmpeg(
            &[
                "-f",
                format,
                "-i",
                "-",
                "-c:v",
                "copy",
                "-bsf:v",
                "trace_headers",
                "-f",
                "null",
                "-",
            ],
            stream,
        )?;
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "ffmpeg failed: {log}");
        assert!(
            !log.lines().any(|line| {
                // ffmpeg's decoder complains of the slice data, which
                // isn't real.
                let line = line.to_ascii_lowercase();
                line.starts_with("[trace_headers")
                    && ["error", "invalid", "failed", "out of range"]
                        .iter()
                        .any(|word| line.contains(word))
            }),
            "ffmpeg complained: {log}"
        );
        // "[trace_headers @ 0x…] 26          general_level_idc   01111011 = 123"
        Some(
            log.lines()
                .filter(|line| line.starts_with("[trace_headers"))
                // The parameter sets come first as extradata, then in the
                // packets.
                .skip_while(|line| !line.contains("] Packet:"))
                .filter_map(|line| {
                    let (fields, value) = line.rsplit_once(" = ")?;
                    let name = fields.split_whitespace().nth(4)?.to_owned();
                    Some((name, value.trim().parse().ok()?))
                })
                .collect(),
        )
    }

    /// The values of `name`, in the order the stream gives them.
    fn values(trace: &[(String, i64)], name: &str) -> Vec<i64> {
        trace
            .iter()
            .filter(|(field, _)| field == name)
            .map(|&(_, value)| value)
            .collect()
    }

    /// A plane of `width` by `height` samples with something different in
    /// each.
    fn plane(width: usize, height: usize, seed: u8) -> Vec<u8> {
        (0..width * height)
            .map(|index| {
                let (x, y) = (index % width, index / width);
                ((x * 7 + y * 13) as u8).wrapping_add(seed) | 1
            })
            .collect()
    }

    /// An H.264 picture: the slice header, then every macroblock as raw
    /// samples (`I_PCM`, CAVLC), so ffmpeg decodes it exactly.
    fn pcm_picture(stream: &H264Stream, slice: &H264Slice, planes: [&[u8]; 3]) -> Packed {
        assert!(!stream.cabac && slice.idr);
        let mut bits = stream.slice_header_bits(slice);
        let (width, height) = (stream.width as usize, stream.height as usize);
        let sample = |plane: &[u8], plane_width: usize, plane_height: usize, x: usize, y: usize| {
            // The picture's edges extend over the macroblocks it crops.
            plane[y.min(plane_height - 1) * plane_width + x.min(plane_width - 1)]
        };
        for mb_y in 0..stream.height_in_mbs() as usize {
            for mb_x in 0..stream.width_in_mbs() as usize {
                // mb_type I_PCM, then pcm_alignment_zero_bit.
                bits.ue(25);
                while !bits.aligned() {
                    bits.flag(false);
                }
                let mut samples = Vec::with_capacity(384);
                for y in 0..16 {
                    for x in 0..16 {
                        samples.push(sample(
                            planes[0],
                            width,
                            height,
                            mb_x * 16 + x,
                            mb_y * 16 + y,
                        ));
                    }
                }
                for chroma in &planes[1..] {
                    for y in 0..8 {
                        for x in 0..8 {
                            samples.push(sample(
                                chroma,
                                width / 2,
                                height / 2,
                                mb_x * 8 + x,
                                mb_y * 8 + y,
                            ));
                        }
                    }
                }
                bits.bytes(&samples);
            }
        }
        bits.trailing();
        Packed::nal(&[H264_IDR_SLICE], &bits)
    }

    /// An H.264 P picture whose every macroblock is skipped: a copy of the
    /// one before.
    fn skipped_picture(stream: &H264Stream, slice: &H264Slice) -> Packed {
        assert!(!stream.cabac && !slice.idr);
        let mut bits = stream.slice_header_bits(slice);
        bits.ue(stream.width_in_mbs() * stream.height_in_mbs());
        bits.trailing();
        Packed::nal(&[H264_SLICE], &bits)
    }

    #[test]
    fn ffmpeg_decodes_the_h264_headers_exactly() {
        for profile in [
            H264Profile::ConstrainedBaseline,
            H264Profile::Main,
            H264Profile::High,
        ] {
            // A size that crops part of a macroblock each way.
            let (width, height) = (100, 60);
            let mut stream = H264Stream::new(profile, width, height, 60, 6_000_000);
            // Raw macroblocks are written in CAVLC.
            stream.cabac = false;
            let first = [plane(100, 60, 0), plane(50, 30, 40), plane(50, 30, 90)];
            let second = [plane(100, 60, 17), plane(50, 30, 3), plane(50, 30, 200)];
            fn planes(picture: &[Vec<u8>; 3]) -> [&[u8]; 3] {
                [&picture[0], &picture[1], &picture[2]]
            }
            // An IDR, two pictures after it, another IDR and one after it.
            let slices = [
                (true, 0, 0),
                (false, 1, 0),
                (false, 2, 0),
                (true, 0, 1),
                (false, 1, 0),
            ];
            let mut stream_data = Vec::new();
            let mut expected = Vec::new();
            for (index, (idr, frame_num, idr_pic_id)) in slices.into_iter().enumerate() {
                let slice = H264Slice {
                    idr,
                    frame_num,
                    idr_pic_id,
                };
                let picture = if index < 3 { &first } else { &second };
                let unit = if idr {
                    stream
                        .parameter_sets()
                        .then(pcm_picture(&stream, &slice, planes(picture)))
                } else {
                    skipped_picture(&stream, &slice)
                };
                stream_data.extend_from_slice(&unit.data);
                expected.extend(picture.iter().flatten().copied());
            }
            let Some(decoded) = ffmpeg(
                &[
                    "-v", "error", "-f", "h264", "-i", "-", "-f", "rawvideo", "-pix_fmt",
                    "yuv420p", "-",
                ],
                &stream_data,
            ) else {
                return;
            };
            assert!(
                decoded.status.success() && decoded.stderr.is_empty(),
                "{profile:?}: {}",
                String::from_utf8_lossy(&decoded.stderr)
            );
            assert!(
                decoded.stdout == expected,
                "{profile:?}: the decoded pictures differ from those coded ({} bytes, not {})",
                decoded.stdout.len(),
                expected.len()
            );
            let Some(probe) = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-f", "h264", "-show_entries"])
                .arg("stream=profile,level,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries,has_b_frames")
                .args(["-of", "compact=p=0", "-i", "pipe:0"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .ok()
                .and_then(|mut child| {
                    use std::io::Write;
                    child.stdin.take()?.write_all(&stream_data).ok()?;
                    child.wait_with_output().ok()
                })
            else {
                continue;
            };
            let name = match profile {
                H264Profile::ConstrainedBaseline => "Constrained Baseline",
                H264Profile::Main => "Main",
                H264Profile::High => "High",
            };
            assert_eq!(
                String::from_utf8_lossy(&probe.stdout).trim(),
                format!(
                    "profile={name}|width=100|height=60|has_b_frames=0|pix_fmt=yuv420p|level=30|color_range=tv|color_space=bt709|color_transfer=bt709|color_primaries=bt709"
                )
            );
        }
    }

    #[test]
    fn ffmpeg_reads_the_h264_cabac_headers() {
        let stream = H264Stream::new(H264Profile::High, 1920, 1080, 60, 12_000_000);
        let mut data = stream.parameter_sets();
        for slice in [
            H264Slice {
                idr: true,
                frame_num: 0,
                idr_pic_id: 3,
            },
            H264Slice {
                idr: false,
                frame_num: 65_535,
                idr_pic_id: 0,
            },
        ] {
            // CABAC slice data starts at a byte boundary, after ones; the
            // rest isn't read.
            let mut bits = stream.slice_header_bits(&slice);
            while !bits.aligned() {
                bits.flag(true);
            }
            bits.bytes(&[0xff; 4]);
            let header = if slice.idr {
                H264_IDR_SLICE
            } else {
                H264_SLICE
            };
            data = data.then(Packed::nal(&[header], &bits));
        }
        let Some(trace) = trace("h264", &data.data) else {
            return;
        };
        let value = |name| values(&trace, name);
        assert_eq!(value("entropy_coding_mode_flag"), [1]);
        assert_eq!(value("transform_8x8_mode_flag"), [1]);
        assert_eq!(value("frame_crop_bottom_offset"), [4]);
        assert_eq!(value("max_num_reorder_frames"), [0]);
        assert_eq!(value("frame_num"), [0, 65_535]);
        assert_eq!(value("idr_pic_id"), [3]);
        assert_eq!(value("cabac_init_idc"), [0]);
        assert_eq!(value("slice_qp_delta"), [0, 0]);
    }

    fn hevc_tools() -> [HevcTools; 3] {
        let everything = HevcTools {
            amp: true,
            sao: true,
            temporal_mvp: true,
            strong_intra_smoothing: true,
            sign_data_hiding: true,
            constrained_intra_pred: true,
            transform_skip: true,
            cu_qp_delta: true,
            cu_qp_delta_depth: 3,
            log2_min_cb: 3,
            log2_max_ctb: 6,
            log2_min_tb: 2,
            log2_max_tb: 5,
            max_transform_depth_inter: 2,
            max_transform_depth_intra: 2,
        };
        let nothing = HevcTools {
            amp: false,
            sao: false,
            temporal_mvp: false,
            strong_intra_smoothing: false,
            sign_data_hiding: false,
            constrained_intra_pred: false,
            transform_skip: false,
            cu_qp_delta: false,
            cu_qp_delta_depth: 0,
            ..everything
        };
        [HevcTools::default(), everything, nothing]
    }

    #[test]
    fn ffmpeg_reads_the_h265_headers() {
        for tools in hevc_tools() {
            for kind in [HevcSliceType::P, HevcSliceType::LowDelayB] {
                let label = format!("{tools:?} {kind:?}");
                let stream = HevcStream::new(1366, 768, (16, 16), 60, 12_000_000, tools);
                let mut data = stream.parameter_sets();
                for slice in [
                    HevcSlice {
                        kind: HevcSliceType::I,
                        poc: 0,
                    },
                    HevcSlice { kind, poc: 1 },
                    HevcSlice { kind, poc: 70_000 },
                ] {
                    let mut header = stream.slice_header(&slice);
                    assert_eq!(header.bits % 8, 0, "{label}: slice headers end aligned");
                    header.data.extend_from_slice(&[0xff; 4]);
                    data = data.then(Packed {
                        bits: header.data.len() as u32 * 8,
                        data: header.data,
                    });
                }
                let Some(trace) = trace("hevc", &data.data) else {
                    return;
                };
                let value = |name| values(&trace, name);
                let flag = |set: bool| i64::from(set);
                assert_eq!(value("general_profile_idc"), [1, 1], "{label}");
                assert_eq!(value("general_level_idc"), [120, 120], "{label}");
                assert_eq!(value("pic_width_in_luma_samples"), [1376], "{label}");
                assert_eq!(value("pic_height_in_luma_samples"), [768], "{label}");
                assert_eq!(value("conf_win_right_offset"), [5], "{label}");
                assert_eq!(value("conf_win_bottom_offset"), [0], "{label}");
                assert_eq!(value("colour_primaries"), [1], "{label}");
                assert_eq!(value("transfer_characteristics"), [1], "{label}");
                assert_eq!(value("matrix_coefficients"), [1], "{label}");
                assert_eq!(value("video_full_range_flag"), [0], "{label}");
                assert_eq!(value("sps_max_num_reorder_pics[0]"), [0], "{label}");
                assert_eq!(value("amp_enabled_flag"), [flag(tools.amp)], "{label}");
                assert_eq!(
                    value("log2_diff_max_min_luma_coding_block_size"),
                    [i64::from(tools.log2_max_ctb - tools.log2_min_cb)],
                    "{label}"
                );
                assert_eq!(
                    value("cu_qp_delta_enabled_flag"),
                    [flag(tools.cu_qp_delta)],
                    "{label}"
                );
                let expected: &[i64] = if tools.cu_qp_delta {
                    &[tools.cu_qp_delta_depth as i64]
                } else {
                    &[]
                };
                assert_eq!(value("diff_cu_qp_delta_depth"), expected, "{label}");
                assert_eq!(
                    value("slice_type"),
                    [2, i64::from(kind.code()), i64::from(kind.code())],
                    "{label}"
                );
                assert_eq!(
                    value("slice_pic_order_cnt_lsb"),
                    [1, 70_000 % 65_536],
                    "{label}"
                );
                assert_eq!(value("num_negative_pics"), [1, 1], "{label}");
                assert_eq!(value("used_by_curr_pic_s0_flag[0]"), [1, 1], "{label}");
                let expected: &[i64] = if tools.temporal_mvp { &[1, 1] } else { &[] };
                assert_eq!(
                    value("slice_temporal_mvp_enabled_flag"),
                    expected,
                    "{label}"
                );
                let expected: &[i64] = if tools.sao { &[1, 1, 1] } else { &[] };
                assert_eq!(value("slice_sao_luma_flag"), expected, "{label}");
                let expected: &[i64] = if kind == HevcSliceType::LowDelayB {
                    &[0, 0]
                } else {
                    &[]
                };
                assert_eq!(value("mvd_l1_zero_flag"), expected, "{label}");
                assert_eq!(value("five_minus_max_num_merge_cand"), [0, 0], "{label}");
                assert_eq!(value("slice_qp_delta"), [0, 0, 0], "{label}");
                assert_eq!(
                    value("slice_loop_filter_across_slices_enabled_flag"),
                    [1, 1, 1],
                    "{label}"
                );
            }
        }
    }
}
