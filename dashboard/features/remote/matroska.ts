// Video-only Matroska as the native viewer records it (remote/src/
// matroska.rs): a segment of unknown size, then one cluster per frame, so
// each frame is written once, as it arrives, and a recording that stops
// short plays up to its last frame.
import {
  Bits,
  H264_PPS,
  H264_SPS,
  H265_PPS,
  H265_SPS,
  H265_VPS,
  ParameterSetError,
  hevcProfile,
  parameterSet,
} from "./codec.ts";
import type { VideoCodec, VideoFormat } from "./protocol.ts";
import { annexBUnits } from "./video.ts";

const ascii = (text: string) => new TextEncoder().encode(text);

function concat(parts: readonly Uint8Array[]): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(parts.reduce((sum, part) => sum + part.length, 0));
  let at = 0;
  for (const part of parts) {
    out.set(part, at);
    at += part.length;
  }
  return out;
}

// An EBML element: its ID, its size as a variable-length integer, its data.
export function element(id: number, data: Uint8Array): Uint8Array<ArrayBuffer> {
  const idBytes: number[] = [];
  for (let value = id; value > 0; value = Math.floor(value / 256)) idBytes.unshift(value % 256);
  const length = data.length;
  let width = 1;
  while (width < 8 && length >= 2 ** (7 * width) - 1) width += 1;
  const size: number[] = [];
  let value = length + 2 ** (7 * width);
  for (let index = 0; index < width; index += 1) {
    size.unshift(value % 256);
    value = Math.floor(value / 256);
  }
  return concat([Uint8Array.from(idBytes), Uint8Array.from(size), data]);
}

// An unsigned integer element, in as few bytes as hold it.
export function uint(id: number, value: number): Uint8Array<ArrayBuffer> {
  const bytes: number[] = [];
  for (let rest = value; rest > 0; rest = Math.floor(rest / 256)) bytes.unshift(rest % 256);
  return element(id, Uint8Array.from(bytes.length ? bytes : [0]));
}

const u16 = (value: number) => [value >> 8, value & 0xff];

function withLength(unit: Uint8Array): Uint8Array {
  if (unit.length > 0xffff) throw new ParameterSetError("A video parameter set is too long");
  return concat([Uint8Array.from(u16(unit.length)), unit]);
}

function required(codec: VideoCodec, data: Uint8Array, type: number): Uint8Array {
  const unit = parameterSet(codec, data, type);
  if (!unit) throw new ParameterSetError("Keyframe is missing a video parameter set");
  return unit;
}

// The profiles whose SPS gives chroma format and bit depths.
const HIGH_PROFILES = new Set([100, 110, 122, 144, 44, 83, 86, 118, 128, 138, 139, 134, 135]);

// The track's decoder configuration: an AVCDecoderConfigurationRecord or an
// HEVCDecoderConfigurationRecord, from the keyframe's parameter sets.
export function codecPrivate(codec: VideoCodec, data: Uint8Array): Uint8Array<ArrayBuffer> {
  if (codec === "H264") {
    const sps = required(codec, data, H264_SPS);
    const pps = required(codec, data, H264_PPS);
    if (sps.length < 4) throw new ParameterSetError("Truncated AVC SPS");
    const parts: Uint8Array[] = [Uint8Array.from([1, sps[1], sps[2], sps[3], 0xff, 0xe1]), withLength(sps), Uint8Array.of(1), withLength(pps)];
    if (HIGH_PROFILES.has(sps[1])) {
      const bits = new Bits(sps.subarray(4));
      bits.ue(); // seq_parameter_set_id
      const chroma = bits.ue();
      if (chroma > 3) throw new ParameterSetError("Invalid AVC chroma format");
      if (chroma === 3) bits.read(1);
      const luma = bits.ue();
      const chromaDepth = bits.ue();
      if (luma > 7 || chromaDepth > 7) throw new ParameterSetError("Invalid AVC bit depth");
      parts.push(Uint8Array.from([0xfc | chroma, 0xf8 | luma, 0xf8 | chromaDepth, 0]));
    }
    return concat(parts);
  }
  const vps = required(codec, data, H265_VPS);
  const sps = required(codec, data, H265_SPS);
  const pps = required(codec, data, H265_PPS);
  const profile = hevcProfile(sps);
  const bits = new Bits(sps.subarray(2));
  // Past the profile, tier and level read above.
  bits.read(8 + 96);
  const flags: [number, number][] = [];
  for (let layer = 0; layer < profile.sublayers; layer += 1) flags.push([bits.read(1), bits.read(1)]);
  if (profile.sublayers > 0) for (let layer = profile.sublayers; layer < 8; layer += 1) bits.read(2);
  for (const [profilePresent, levelPresent] of flags) {
    if (profilePresent) bits.read(88);
    if (levelPresent) bits.read(8);
  }
  bits.ue(); // sps_seq_parameter_set_id
  const chroma = bits.ue();
  if (chroma > 3) throw new ParameterSetError("Invalid HEVC chroma format");
  if (chroma === 3) bits.read(1);
  bits.ue();
  bits.ue(); // dimensions
  if (bits.read(1)) for (let edge = 0; edge < 4; edge += 1) bits.ue();
  const luma = bits.ue();
  const chromaDepth = bits.ue();
  if (luma > 7 || chromaDepth > 7) throw new ParameterSetError("Invalid HEVC bit depth");
  const parts: Uint8Array[] = [
    Uint8Array.from([1, ...profile.general]),
    Uint8Array.from([0xf0, 0, 0xfc, 0xfc | chroma, 0xf8 | luma, 0xf8 | chromaDepth, 0, 0, ((profile.sublayers + 1) << 3) | (profile.temporalIdNesting << 2) | 3, 3]),
  ];
  for (const [type, unit] of [[H265_VPS, vps], [H265_SPS, sps], [H265_PPS, pps]] as const) {
    parts.push(Uint8Array.from([0x80 | type, 0, 1]), withLength(unit));
  }
  return concat(parts);
}

// The start of a recording part: the EBML header, an open-ended segment, and
// the one video track, set up from the part's first frame, a keyframe.
export function matroskaHeader(format: VideoFormat, keyframe: Uint8Array): Uint8Array<ArrayBuffer> {
  const privateData = codecPrivate(format.codec, keyframe);
  const header = element(
    0x1a45dfa3,
    concat([uint(0x4286, 1), uint(0x42f7, 1), uint(0x42f2, 4), uint(0x42f3, 8), element(0x4282, ascii("matroska")), uint(0x4287, 4), uint(0x4285, 2)]),
  );
  const segment = Uint8Array.from([0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
  const info = element(0x1549a966, concat([uint(0x2ad7b1, 1_000_000), element(0x4d80, ascii("MeshRMM")), element(0x5741, ascii("MeshRMM"))]));
  const track = concat([
    uint(0xd7, 1),
    uint(0x73c5, 1),
    uint(0x83, 1),
    uint(0x9c, 0),
    element(0x86, ascii(format.codec === "H264" ? "V_MPEG4/ISO/AVC" : "V_MPEGH/ISO/HEVC")),
    element(0x63a2, privateData),
    element(0xe0, concat([uint(0xb0, format.width), uint(0xba, format.height)])),
  ]);
  return concat([header, segment, info, element(0x1654ae6b, element(0xae, track))]);
}

// One frame as a cluster of its own: its time in milliseconds since the
// part's first frame, and its NAL units, each after its length.
export function matroskaCluster(data: Uint8Array, keyframe: boolean, timestampMs: number): Uint8Array<ArrayBuffer> {
  const units = annexBUnits(data);
  if (units.length === 0) throw new ParameterSetError("Video frame has no Annex-B NAL units");
  const parts: Uint8Array[] = [Uint8Array.from([0x81, 0, 0, keyframe ? 0x80 : 0])];
  for (const unit of units) {
    const length = new Uint8Array(4);
    new DataView(length.buffer).setUint32(0, unit.length);
    parts.push(length, unit);
  }
  return element(0x1f43b675, concat([uint(0xe7, Math.max(0, Math.floor(timestampMs))), element(0xa3, concat(parts))]));
}
