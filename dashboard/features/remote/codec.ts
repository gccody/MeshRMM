// What the browser can decode of the Agent's video, and the WebCodecs codec
// string for a stream, read from its keyframe's parameter sets. The Agent
// sends H.264 or H.265, with 4:2:0 or 4:4:4 color, among the profiles the
// viewer says it can show.
import type { ChromaMode, VideoCodec, VideoProfile } from "./protocol.ts";
import { annexBUnits } from "./video.ts";

export class ParameterSetError extends Error {}

// A parameter set's bits, its emulation prevention bytes taken out.
export class Bits {
  readonly #bytes: number[] = [];
  #position = 0;

  constructor(escaped: Uint8Array) {
    let zeros = 0;
    for (const byte of escaped) {
      if (zeros >= 2 && byte === 3) {
        zeros = 0;
        continue;
      }
      this.#bytes.push(byte);
      zeros = byte === 0 ? zeros + 1 : 0;
    }
  }

  read(count: number): number {
    if (this.#position + count > this.#bytes.length * 8) throw new ParameterSetError("Truncated video parameter set");
    let value = 0;
    for (let index = 0; index < count; index += 1) {
      value = value * 2 + ((this.#bytes[this.#position >> 3] >> (7 - (this.#position & 7))) & 1);
      this.#position += 1;
    }
    return value;
  }

  // An Exp-Golomb coded number.
  ue(): number {
    let zeros = 0;
    while (this.read(1) === 0) {
      zeros += 1;
      if (zeros >= 32) throw new ParameterSetError("Invalid Exp-Golomb value");
    }
    return 2 ** zeros - 1 + this.read(zeros);
  }
}

// The NAL unit type of an H.264 or H.265 unit.
export const nalType = (codec: VideoCodec, unit: Uint8Array) => (codec === "H264" ? unit[0] & 0x1f : (unit[0] >> 1) & 0x3f);

export const H264_SPS = 7;
export const H264_PPS = 8;
export const H265_VPS = 32;
export const H265_SPS = 33;
export const H265_PPS = 34;

// The first unit of `type` in an access unit.
export function parameterSet(codec: VideoCodec, data: Uint8Array, type: number): Uint8Array | null {
  return annexBUnits(data).find((unit) => unit.length > 0 && nalType(codec, unit) === type) ?? null;
}

const hex = (value: number) => value.toString(16).toUpperCase();
const hexByte = (value: number) => value.toString(16).padStart(2, "0");

// `avc1.` then the profile, constraint flags and level.
export function h264Codec(data: Uint8Array): string | null {
  const sps = parameterSet("H264", data, H264_SPS);
  return sps && sps.length >= 4 ? `avc1.${hexByte(sps[1])}${hexByte(sps[2])}${hexByte(sps[3])}` : null;
}

// The general profile, tier and level of an H.265 SPS, which the codec
// string and a recording's track both give.
export type HevcProfile = {
  space: number;
  tier: number;
  profile: number;
  compatibility: number;
  // The 48 constraint flag bits, as six bytes.
  constraints: number[];
  level: number;
  // The 12 bytes from general_profile_space to general_level_idc.
  general: number[];
  sublayers: number;
  temporalIdNesting: number;
};

export function hevcProfile(sps: Uint8Array): HevcProfile {
  if (sps.length < 3) throw new ParameterSetError("Truncated HEVC SPS");
  // After the two-byte NAL header.
  const bits = new Bits(sps.subarray(2));
  bits.read(4);
  const sublayers = bits.read(3);
  const temporalIdNesting = bits.read(1);
  const general = Array.from({ length: 12 }, () => bits.read(8));
  return {
    space: general[0] >> 6,
    tier: (general[0] >> 5) & 1,
    profile: general[0] & 0x1f,
    compatibility: ((general[1] << 24) | (general[2] << 16) | (general[3] << 8) | general[4]) >>> 0,
    constraints: general.slice(5, 11),
    level: general[11],
    general,
    sublayers,
    temporalIdNesting,
  };
}

// `hev1.`, the profile space and profile, the compatibility flags in
// reverse bit order, the tier and level, and the constraint bytes without
// the zeros that end them (ISO/IEC 14496-15, annex E).
export function hevcCodec(data: Uint8Array): string | null {
  const sps = parameterSet("H265", data, H265_SPS);
  if (!sps) return null;
  let profile: HevcProfile;
  try {
    profile = hevcProfile(sps);
  } catch {
    return null;
  }
  let reversed = 0;
  for (let bit = 0; bit < 32; bit += 1) if (profile.compatibility & (1 << bit)) reversed |= 1 << (31 - bit);
  const constraints = [...profile.constraints];
  while (constraints.length && constraints[constraints.length - 1] === 0) constraints.pop();
  return [
    "hev1",
    `${["", "A", "B", "C"][profile.space]}${profile.profile}`,
    hex(reversed >>> 0),
    `${profile.tier ? "H" : "L"}${profile.level}`,
    ...constraints.map(hex),
  ].join(".");
}

// The codec string for a keyframe of `codec`, or null when it has no
// parameter sets.
export const codecString = (codec: VideoCodec, keyframe: Uint8Array) => (codec === "H264" ? h264Codec(keyframe) : hevcCodec(keyframe));

// What each profile is asked of the browser as: a level high enough for a
// 4K screen at 60 frames a second.
const PROBES: readonly { profile: VideoProfile; codec: string }[] = [
  { profile: { codec: "H264", chroma: "Yuv420" }, codec: "avc1.640033" },
  { profile: { codec: "H264", chroma: "Yuv444" }, codec: "avc1.F40033" },
  { profile: { codec: "H265", chroma: "Yuv420" }, codec: "hev1.1.6.L153.B0" },
  { profile: { codec: "H265", chroma: "Yuv444" }, codec: "hev1.4.10.L153.B0" },
];

export const profileLabel = (profile: VideoProfile) => `${profile.codec === "H264" ? "H.264" : "H.265"} ${profile.chroma === "Yuv444" ? "4:4:4" : "4:2:0"}`;

export const sameProfile = (one: VideoProfile, two: VideoProfile) => one.codec === two.codec && one.chroma === two.chroma;

// The profiles this browser says it decodes. H.264 4:2:0 is always among
// them: the Agent sends it when nothing else works, and a browser that
// can't decode it says so once the video starts.
export async function decodableProfiles(): Promise<VideoProfile[]> {
  const base: VideoProfile = { codec: "H264", chroma: "Yuv420" };
  if (typeof VideoDecoder === "undefined") return [base];
  const supported = await Promise.all(
    PROBES.map(async ({ profile, codec }) => {
      const support = await VideoDecoder.isConfigSupported({ codec, optimizeForLatency: true }).catch(() => null);
      return support?.supported ? profile : null;
    }),
  );
  const profiles = supported.filter((profile): profile is VideoProfile => profile !== null);
  return profiles.some((profile) => sameProfile(profile, base)) ? profiles : [base, ...profiles];
}

export const supportsChroma = (profiles: readonly VideoProfile[], chroma: ChromaMode) => profiles.some((profile) => profile.chroma === chroma);
