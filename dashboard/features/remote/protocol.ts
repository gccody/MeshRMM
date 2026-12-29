// The messages the browser viewer exchanges with the Agent over the
// `meshrmm-control-v5` data channel and the service channels beside it:
// those of `SessionMessage` (agent/protocol/src/control.rs) that it sends or
// reads, in postcard. A message of another kind decodes as null and is
// ignored.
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
  bytes,
  decode,
  encode,
  i16,
  i32,
  option,
  string,
  struct,
  tuple,
  u16,
  u32,
  u64,
  u64Id,
  units,
  variants,
  vec,
} from "./postcard.ts";

export const CONTROL_CHANNEL = "meshrmm-control-v5";
export const VIDEO_CHANNEL = "meshrmm-video-v1";
// Remote audio, in the format the viewer's `SetAudio` asked for first.
export const AUDIO_PCM_CHANNEL = "meshrmm-audio-v1";
export const AUDIO_OPUS_CHANNEL = "meshrmm-audio-opus-v1";
// Ordered channels of their own for the clipboard, file transfers and
// chat (crates/session-transport), so a large copy or file doesn't hold up
// input. Each peer sends `ServiceChannelReady` on each; until the Agent has
// seen it, the Agent sends that service's messages on the control channel,
// which takes them from the viewer too.
export const CLIPBOARD_CHANNEL = "meshrmm-clipboard-v1";
export const FILE_CHANNEL = "meshrmm-files-v1";
export const CHAT_CHANNEL = "meshrmm-chat-v1";
export const SERVICE_CHANNELS = [CLIPBOARD_CHANNEL, FILE_CHANNEL, CHAT_CHANNEL] as const;
export type ServiceChannel = (typeof SERVICE_CHANNELS)[number];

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
  /** The picture's size before the Agent scaled it down for a slow network. */
  source_width: number;
  source_height: number;
  frames_per_second: number;
  codec: VideoCodec;
  pixel_format: PixelFormat;
  bitrate_bits_per_second: number;
};

export type VideoProfile = { codec: VideoCodec; chroma: ChromaMode };

export const QUALITY_PRESETS = ["Auto", "Sharp", "Smooth"] as const;
export type QualityPreset = (typeof QUALITY_PRESETS)[number];
// A preset and, for a metered link, the most video bits a second the Agent
// may send.
export type VideoQuality = { preset: QualityPreset; bandwidth_limit_bits_per_second: number | null };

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
  | { TypeText: { display_id: DisplayId; text: string } }
  // The technician's Num Lock, sent ahead of each press of a key it changes.
  | { NumLock: { display_id: DisplayId; on: boolean } };

export type SessionCloseAction = "no_action" | "lock" | "logout";
export type AudioFormat = "Pcm16" | "Opus";

// Where a file transfer's files go on the side that receives them.
export type FileDestination =
  | "Documents"
  | "Clipboard"
  // Onto the clipboard, then pasted into what has the focus on the display.
  | { ClipboardPaste: { display_id: DisplayId } }
  // Dropped onto the window at the point, normalized like pointer input.
  | { Drop: { display_id: DisplayId; x: number; y: number } };

// A file transfer (crates/file-transfer): ordered, each message acknowledged.
export type FileMessage =
  | "Available"
  // Asks the peer to pick files and send them to Documents.
  | "Pick"
  | { Begin: { id: bigint; destination: FileDestination } }
  // A folder when `size` is null.
  | { Entry: { id: bigint; path: string; size: number | null } }
  | { Chunk: { id: bigint; data: Uint8Array } }
  | { EndEntry: { id: bigint; sha256: Uint8Array } }
  | { Finish: { id: bigint } }
  | { Ack: { id: bigint } }
  | { Error: { id: bigint; reason: string } }
  | { Totals: { id: bigint; bytes: number; entries: number } };

// A stroke drawn over the viewed display, its points normalized like
// pointer input.
export type Annotation =
  | { Start: { display_id: DisplayId; x: number; y: number } }
  | { Extend: { display_id: DisplayId; x: number; y: number } }
  | "Clear";

// What the Agent can do with Windows sign-in prompts in the session. It
// never carries a password.
export type CredentialState = {
  available: boolean;
  saved: boolean;
  prompt_active: boolean;
  can_autofill: boolean;
  prompt_ready: boolean;
  message: string;
};

// One copy, in each format it came in (agent/protocol/src/clipboard.rs).
export type ClipboardImage = { width: number; height: number; rgba: Uint8Array };
export type ClipboardContent = {
  text: string | null;
  html: string | null;
  image: ClipboardImage | null;
  // What a copy too large to send held.
  left_out: { bytes: number; image: [number, number] | null } | null;
};

// Lets the viewer place the Agent's timestamps, such as a frame's, on its
// own clock: it sends a probe about once a second, and the Agent answers
// each at once. In microseconds.
export type ClockSync =
  // `sent_us` is on the viewer's clock.
  | { Probe: { sent_us: number } }
  // `received_us` and `sent_us` are on the clock video timestamps use.
  | { Reply: { probe_sent_us: number; received_us: number; sent_us: number } };

// Where the Agent stands with a desktop whose user has not accepted the
// session. The session goes on with the display it shows; picking another
// takes the question back.
export type DesktopApproval = {
  session: DesktopSession;
  state:
    // Its user is being asked, for this long.
    | { Waiting: { remaining_seconds: number; refuse_unanswered: boolean } }
    | "Declined"
    // Nobody answered, which company policy takes as a refusal.
    | "Unanswered"
    // Nobody is asked any more.
    | "Over";
};

export type SessionMessage =
  // From the Agent.
  | { DeviceState: { platform: DevicePlatform; safe_mode: boolean } }
  | { DisplayConfiguration: { displays: Display[]; active_display_id: DisplayId; stream_id: number; format: VideoFormat } }
  | { DisplayCatalog: { displays: Display[] } }
  | { CursorShape: { shape: CursorShape } }
  | { MaintenanceState: { agent_input_blocked: boolean; blacked_out: boolean } }
  | { MaintenanceError: { reason: string } }
  | { Typing: { active: boolean } }
  | { AgentPointerDisplay: { display_id: DisplayId | null } }
  | { CredentialState: CredentialState }
  | { Stop: { reason: string } }
  | { Switching: { reason: string | null } }
  | { DesktopApproval: DesktopApproval }
  // Either way.
  | { Clipboard: { text: string } }
  | { ClipboardChunk: { offset: number; total: number; data: Uint8Array } }
  | { Chat: { text: string } }
  | "ChatAvailable"
  | { FileTransfer: FileMessage }
  | "ServiceChannelReady"
  | { ClockSync: ClockSync }
  // From the viewer.
  | { ViewerCapabilities: { profiles: VideoProfile[]; quality: VideoQuality; chroma: ChromaMode; headless_resolution: HeadlessResolution } }
  | { SetAudio: { enabled: boolean; formats: AudioFormat[] } }
  | { RequestKeyframe: { stream_id: number } }
  | { SelectDisplay: { display_id: DisplayId } }
  | { Input: RemoteInput }
  | "StopTyping"
  | "KeysHeld"
  | { SetQuality: { quality: VideoQuality } }
  | { SetChroma: { mode: ChromaMode } }
  | { VideoProfileRejected: { profile: VideoProfile; reason: string } }
  | "SendSecureAttention"
  | { SetVideoPaused: { paused: boolean } }
  | { SetPreventIdleLock: { enabled: boolean } }
  | { SetSessionCloseAction: { action: SessionCloseAction } }
  | { SetClearClipboardOnClose: { enabled: boolean } }
  | { SetDisplayBorder: { enabled: boolean } }
  | { SetWallpaperHidden: { hidden: boolean } }
  | { SetRecording: { enabled: boolean } }
  | { SetCursorCapture: { enabled: boolean } }
  | { SetHeadlessResolution: { resolution: HeadlessResolution } }
  | { SetAgentInputBlocked: { blocked: boolean } }
  | { SetBlackout: { enabled: boolean } }
  | "PromptForCredentials"
  | "AutofillCredentials"
  | "ForgetCredentials"
  | { Annotate: Annotation }
  | { Restart: { safe_mode: boolean } };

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
  source_width: u32,
  source_height: u32,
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
  NumLock: [7, struct({ display_id: u32, on: bool })],
});

const enabled = struct({ enabled: bool });

const fileDestination = variants<FileDestination>({
  Documents: [0, null],
  Clipboard: [1, null],
  ClipboardPaste: [2, struct({ display_id: u32 })],
  Drop: [3, struct({ display_id: u32, x: u16, y: u16 })],
});

const fileMessage = variants<FileMessage>({
  Available: [0, null],
  Pick: [1, null],
  Begin: [2, struct({ id: u64Id, destination: fileDestination })],
  Entry: [3, struct({ id: u64Id, path: string, size: option(u64) })],
  Chunk: [4, struct({ id: u64Id, data: bytes })],
  EndEntry: [5, struct({ id: u64Id, sha256: bytes })],
  Finish: [6, struct({ id: u64Id })],
  Ack: [7, struct({ id: u64Id })],
  Error: [8, struct({ id: u64Id, reason: string })],
  Totals: [9, struct({ id: u64Id, bytes: u64, entries: u64 })],
});

const point = struct({ display_id: u32, x: u16, y: u16 });
const annotation = variants<Annotation>({ Start: [0, point], Extend: [1, point], Clear: [2, null] });

const videoProfile = struct<VideoProfile>({ codec: videoCodec, chroma: chromaMode });
const videoQuality = struct<VideoQuality>({ preset: units(QUALITY_PRESETS), bandwidth_limit_bits_per_second: option(u32) });

const clockSync = variants<ClockSync>({
  Probe: [0, struct({ sent_us: u64 })],
  Reply: [1, struct({ probe_sent_us: u64, received_us: u64, sent_us: u64 })],
});

// Each message's index in `SessionMessage`, which postcard writes first.
const sessionMessage: Codec<SessionMessage> = variants<SessionMessage>({
  RequestKeyframe: [4, struct({ stream_id: u32 })],
  ClockSync: [6, clockSync],
  Stop: [7, struct({ reason: string })],
  DisplayConfiguration: [8, struct({ displays: vec(display), active_display_id: u32, stream_id: u32, format: videoFormat })],
  SelectDisplay: [9, struct({ display_id: u32 })],
  Input: [10, remoteInput],
  CursorShape: [11, struct({ shape: units(CURSOR_SHAPES) })],
  Clipboard: [12, struct({ text: string })],
  ViewerCapabilities: [13, struct({
    profiles: vec(videoProfile),
    quality: videoQuality,
    chroma: chromaMode,
    headless_resolution: headlessResolution,
  })],
  SetQuality: [14, struct({ quality: videoQuality })],
  SetChroma: [15, struct({ mode: chromaMode })],
  VideoProfileRejected: [16, struct({ profile: videoProfile, reason: string })],
  Chat: [17, struct({ text: string })],
  ChatAvailable: [18, null],
  FileTransfer: [19, fileMessage],
  SetAgentInputBlocked: [20, struct({ blocked: bool })],
  MaintenanceState: [21, struct({ agent_input_blocked: bool, blacked_out: bool })],
  SetBlackout: [22, enabled],
  MaintenanceError: [23, struct({ reason: string })],
  SendSecureAttention: [24, null],
  ClipboardChunk: [25, struct({ offset: u32, total: u32, data: bytes })],
  ServiceChannelReady: [26, null],
  SetCursorCapture: [27, enabled],
  SetWallpaperHidden: [28, struct({ hidden: bool })],
  SetDisplayBorder: [29, enabled],
  AgentPointerDisplay: [30, struct({ display_id: option(u32) })],
  SetPreventIdleLock: [31, enabled],
  SetRecording: [32, enabled],
  SetSessionCloseAction: [33, struct({ action: units<SessionCloseAction>(["no_action", "lock", "logout"]) })],
  SetClearClipboardOnClose: [34, enabled],
  PromptForCredentials: [35, null],
  AutofillCredentials: [36, null],
  ForgetCredentials: [37, null],
  CredentialState: [38, struct<CredentialState>({
    available: bool,
    saved: bool,
    prompt_active: bool,
    can_autofill: bool,
    prompt_ready: bool,
    message: string,
  })],
  SetAudio: [39, struct({ enabled: bool, formats: vec(units<AudioFormat>(["Pcm16", "Opus"])) })],
  Annotate: [40, annotation],
  Restart: [41, struct({ safe_mode: bool })],
  DeviceState: [42, struct({ platform: units<DevicePlatform>(["windows", "macos", "linux"]), safe_mode: bool })],
  SetHeadlessResolution: [43, struct({ resolution: headlessResolution })],
  StopTyping: [44, null],
  Typing: [45, struct({ active: bool })],
  DisplayCatalog: [46, struct({ displays: vec(display) })],
  SetVideoPaused: [47, struct({ paused: bool })],
  Switching: [48, struct({ reason: option(string) })],
  DesktopApproval: [49, struct<DesktopApproval>({
    session: desktopSession,
    state: variants<DesktopApproval["state"]>({
      Waiting: [0, struct({ remaining_seconds: u32, refuse_unanswered: bool })],
      Declined: [1, null],
      Unanswered: [2, null],
      Over: [3, null],
    }),
  })],
  KeysHeld: [50, null],
});

const clipboardContent = struct<ClipboardContent>({
  text: option(string),
  html: option(string),
  image: option(struct<ClipboardImage>({ width: u32, height: u32, rgba: bytes })),
  left_out: option(struct({ bytes: u64, image: option(tuple<[number, number]>(u32, u32)) })),
});

export function encodeClipboard(content: ClipboardContent): Uint8Array<ArrayBuffer> {
  return encode(clipboardContent, content);
}

export function decodeClipboard(bytes: Uint8Array): ClipboardContent {
  return decode(clipboardContent, bytes);
}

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
