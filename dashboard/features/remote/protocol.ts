// The control messages the browser viewer exchanges with the Agent over the
// `meshrmm-control-v5` data channel: those of `SessionMessage`
// (agent/protocol/src/control.rs) that it sends or reads, in postcard. A
// message of another kind decodes as null and is ignored.
//
// Values have the shape serde_json gives the Rust types. Both this codec
// (tests/remote-protocol.test.mjs) and the Rust crate
// (agent/protocol/tests/web_viewer.rs) are checked against
// agent/protocol/tests/fixtures/web-viewer-messages.json, so the two can't
// drift apart unnoticed.
import {
  type Codec,
  UnknownVariant,
  bool,
  decode,
  encode,
  i16,
  i32,
  string,
  struct,
  u16,
  u32,
  units,
  variants,
  vec,
} from "./postcard.ts";

export const CONTROL_CHANNEL = "meshrmm-control-v5";
export const VIDEO_CHANNEL = "meshrmm-video-v1";

export type DisplayId = number;
// The display that shows every monitor at once.
export const ALL_DISPLAYS_ID: DisplayId = 0xffff_fffe;

export type DesktopSession =
  | "Console"
  | "Background"
  | { Rdp: { id: number; user: string } }
  | { Graphical: { id: string; user: string; kind: string } };

export type Display = {
  session: DesktopSession;
  id: DisplayId;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  primary: boolean;
};

export type VideoCodec = "H264" | "H265";
export type ChromaMode = "Yuv420" | "Yuv444";
export type PixelFormat = "Nv12" | "Ayuv";

export type VideoFormat = {
  width: number;
  height: number;
  frames_per_second: number;
  codec: VideoCodec;
  pixel_format: PixelFormat;
  bitrate_bits_per_second: number;
};

export type VideoProfile = { codec: VideoCodec; chroma: ChromaMode };

export const QUALITY_PRESETS = ["DataSaver", "Balanced", "BestQuality", "UltraDataSaver"] as const;
export type QualityPreset = (typeof QUALITY_PRESETS)[number];

export type HeadlessResolution = { width: number; height: number };

export type DevicePlatform = "windows" | "macos" | "linux";

export const CURSOR_SHAPES = [
  "Default",
  "Text",
  "Wait",
  "Crosshair",
  "UpArrow",
  "ResizeNorthWestSouthEast",
  "ResizeNorthEastSouthWest",
  "ResizeWestEast",
  "ResizeNorthSouth",
  "Move",
  "NotAllowed",
  "Pointer",
  "Progress",
  "Help",
  "Pin",
  "Person",
] as const;
export type CursorShape = (typeof CURSOR_SHAPES)[number];

export type PointerButton = "Left" | "Right" | "Middle" | "Back" | "Forward";

export type RemoteInput =
  | { PointerMove: { display_id: DisplayId; x: number; y: number } }
  | { PointerButton: { display_id: DisplayId; button: PointerButton; pressed: boolean } }
  | { PointerButtonAt: { display_id: DisplayId; x: number; y: number; button: PointerButton; pressed: boolean } }
  | { Wheel: { display_id: DisplayId; horizontal: number; vertical: number } }
  | { WheelAt: { display_id: DisplayId; x: number; y: number; horizontal: number; vertical: number } }
  | { Key: { display_id: DisplayId; scan_code: number; extended: boolean; pressed: boolean } }
  | { TypeText: { display_id: DisplayId; text: string } };

export type SessionCloseAction = "no_action" | "lock" | "logout";
export type AudioFormat = "Pcm16" | "Opus";

export type SessionMessage =
  // From the Agent.
  | { DeviceState: { platform: DevicePlatform; safe_mode: boolean } }
  | { DisplayConfiguration: { displays: Display[]; active_display_id: DisplayId; stream_id: number; format: VideoFormat } }
  | { DisplayCatalog: { displays: Display[] } }
  | { CursorShape: { shape: CursorShape } }
  | { MaintenanceState: { agent_input_blocked: boolean; blacked_out: boolean } }
  | { MaintenanceError: { reason: string } }
  | { Typing: { active: boolean } }
  | { Stop: { reason: string } }
  // From the viewer.
  | { ViewerCapabilities: { profiles: VideoProfile[]; quality: QualityPreset; chroma: ChromaMode; headless_resolution: HeadlessResolution } }
  | { SetAudio: { enabled: boolean; formats: AudioFormat[] } }
  | { RequestKeyframe: { stream_id: number } }
  | { SelectDisplay: { display_id: DisplayId } }
  | { Input: RemoteInput }
  | "StopTyping"
  | { SetQuality: { preset: QualityPreset } }
  | "SendSecureAttention"
  | { SetVideoPaused: { paused: boolean } }
  | { SetPreventIdleLock: { enabled: boolean } }
  | { SetSessionCloseAction: { action: SessionCloseAction } }
  | { SetClearClipboardOnClose: { enabled: boolean } }
  | { SetDisplayBorder: { enabled: boolean } }
  | { SetWallpaperHidden: { hidden: boolean } }
  | { SetRecording: { enabled: boolean } }
  | { SetCursorCapture: { enabled: boolean } }
  | { SetHeadlessResolution: { resolution: HeadlessResolution } };

const desktopSession = variants<DesktopSession>({
  Console: [0, null],
  Background: [1, null],
  Rdp: [2, struct({ id: u32, user: string })],
  Graphical: [3, struct({ id: string, user: string, kind: string })],
});

const display = struct<Display>({
  session: desktopSession,
  id: u32,
  name: string,
  x: i32,
  y: i32,
  width: u32,
  height: u32,
  primary: bool,
});

const videoCodec = units<VideoCodec>(["H264", "H265"]);
const chromaMode = units<ChromaMode>(["Yuv420", "Yuv444"]);

const videoFormat = struct<VideoFormat>({
  width: u32,
  height: u32,
  frames_per_second: u16,
  codec: videoCodec,
  pixel_format: units<PixelFormat>(["Nv12", "Ayuv"]),
  bitrate_bits_per_second: u32,
});

const headlessResolution = struct<HeadlessResolution>({ width: u32, height: u32 });
const pointerButton = units<PointerButton>(["Left", "Right", "Middle", "Back", "Forward"]);

const remoteInput = variants<RemoteInput>({
  PointerMove: [0, struct({ display_id: u32, x: u16, y: u16 })],
  PointerButton: [1, struct({ display_id: u32, button: pointerButton, pressed: bool })],
  PointerButtonAt: [2, struct({ display_id: u32, x: u16, y: u16, button: pointerButton, pressed: bool })],
  Wheel: [3, struct({ display_id: u32, horizontal: i16, vertical: i16 })],
  WheelAt: [4, struct({ display_id: u32, x: u16, y: u16, horizontal: i16, vertical: i16 })],
  Key: [5, struct({ display_id: u32, scan_code: u16, extended: bool, pressed: bool })],
  TypeText: [6, struct({ display_id: u32, text: string })],
});

const enabled = struct({ enabled: bool });

// Each message's index in `SessionMessage`, which postcard writes first.
const sessionMessage: Codec<SessionMessage> = variants<SessionMessage>({
  RequestKeyframe: [4, struct({ stream_id: u32 })],
  Stop: [7, struct({ reason: string })],
  DisplayConfiguration: [8, struct({ displays: vec(display), active_display_id: u32, stream_id: u32, format: videoFormat })],
  SelectDisplay: [9, struct({ display_id: u32 })],
  Input: [10, remoteInput],
  CursorShape: [11, struct({ shape: units(CURSOR_SHAPES) })],
  ViewerCapabilities: [13, struct({
    profiles: vec(struct<VideoProfile>({ codec: videoCodec, chroma: chromaMode })),
    quality: units(QUALITY_PRESETS),
    chroma: chromaMode,
    headless_resolution: headlessResolution,
  })],
  SetQuality: [14, struct({ preset: units(QUALITY_PRESETS) })],
  MaintenanceState: [21, struct({ agent_input_blocked: bool, blacked_out: bool })],
  MaintenanceError: [23, struct({ reason: string })],
  SendSecureAttention: [24, null],
  SetCursorCapture: [27, enabled],
  SetWallpaperHidden: [28, struct({ hidden: bool })],
  SetDisplayBorder: [29, enabled],
  SetPreventIdleLock: [31, enabled],
  SetRecording: [32, enabled],
  SetSessionCloseAction: [33, struct({ action: units<SessionCloseAction>(["no_action", "lock", "logout"]) })],
  SetClearClipboardOnClose: [34, enabled],
  SetAudio: [39, struct({ enabled: bool, formats: vec(units<AudioFormat>(["Pcm16", "Opus"])) })],
  DeviceState: [42, struct({ platform: units<DevicePlatform>(["windows", "macos", "linux"]), safe_mode: bool })],
  SetHeadlessResolution: [43, struct({ resolution: headlessResolution })],
  StopTyping: [44, null],
  Typing: [45, struct({ active: bool })],
  DisplayCatalog: [46, struct({ displays: vec(display) })],
  SetVideoPaused: [47, struct({ paused: bool })],
});

export function encodeMessage(message: SessionMessage): Uint8Array<ArrayBuffer> {
  return encode(sessionMessage, message);
}

// The message, or null for a kind this viewer doesn't handle. Throws for
// bytes that are not a message.
export function decodeMessage(bytes: Uint8Array): SessionMessage | null {
  try {
    return decode(sessionMessage, bytes);
  } catch (error) {
    if (error instanceof UnknownVariant) return null;
    throw error;
  }
}
