// A remote session in the browser: the website's counterpart of the native
// viewer (remote/src/transport). The page opens a session through a
// handoff; then each attempt signals over the server's WebSocket, answers
// the Agent's WebRTC offer, and takes the channels the Agent opens: control
// and video, the device's sound, and the clipboard, files and chat. A
// failed attempt resumes the session and tries again, as the native viewer
// does, until the session can't go on.
//
// The page reads `snapshot` through `subscribe`, and gives the session the
// canvas to draw on and take input from.
import { apiFetch, asSentence, expectJson } from "../../lib/http";
import { readPreference, writePreference } from "../../lib/preferences";
import type { Picked } from "../files/picked.ts";
import { fromDrop } from "../files/picked.ts";
import { RemoteAudio, playableFormats } from "./audio.ts";
import { appendMessage, chatTextProblem, EMPTY_CHAT, type ChatState } from "./chat.ts";
import {
  ClipboardReceiver,
  clipboardMessages,
  clipboardReadGranted,
  hasFormats,
  leftOutProblem,
  readComputerClipboard,
  readPaste,
  sameContent,
  writeComputerClipboard,
} from "./clipboard.ts";
import { decodableProfiles, supportsChroma } from "./codec.ts";
import { diagnosticsLines, networkStats, Rate, type NetworkStats } from "./diagnostics.ts";
import { viewerCertificate } from "./identity.ts";
import { Latency } from "./latency.ts";
import {
  Backoff,
  type ConnectionPath,
  DENIED,
  type DesktopAsking,
  type Failure,
  IdleDisconnect,
  type OutgoingSignal,
  type ReconnectReason,
  type RestartMode,
  SESSION_ENDED_CLOSE_CODES,
  STABLE_CONNECTION_MS,
  SUPERSEDED_CLOSE_CODE,
  type SessionBootstrap,
  type SessionGrant,
  type Signal,
  VIEW_ONLY_GRANT,
  candidateInit,
  candidateSignal,
  connectionPath,
  desktopApproval,
  disposition,
  displayChoices,
  effective,
  failureText,
  grantChangeNotice,
  parseBootstrap,
  parseSignal,
  reconnectReason,
  signalProtocols,
  signalSocketUrl,
  typedTextProblem,
} from "./model.ts";
import { type VideoChoice, consoleMonitor, readVideoChoice, saveVideoChoice } from "./video-preferences.ts";
import { VideoPresenter } from "./presenter.ts";
import {
  AUDIO_OPUS_CHANNEL,
  AUDIO_PCM_CHANNEL,
  type Annotation,
  type AudioFormat,
  CHAT_CHANNEL,
  CLIPBOARD_CHANNEL,
  CONTROL_CHANNEL,
  type ChromaMode,
  type ClipboardContent,
  type CredentialState,
  type CursorShape,
  type DevicePlatform,
  type Display,
  type DisplayId,
  FILE_CHANNEL,
  type HeadlessResolution,
  type QualityPreset,
  type VideoQuality,
  type RemoteInput,
  SERVICE_CHANNELS,
  type ServiceChannel,
  type SessionCloseAction,
  type SessionMessage,
  VIDEO_CHANNEL,
  type VideoFormat,
  type VideoProfile,
  decodeMessage,
  encodeMessage,
} from "./protocol.ts";
import { Recorder } from "./recording.ts";
import { resume } from "./resume.ts";
import { canChooseFolder, chooseFolder, downloadSink, folderSink } from "./save.ts";
import { EMPTY_TOOLS, SessionTools, type ToolsSnapshot } from "./session-tools.ts";
import { FileTransfers, IDLE_TRANSFERS, type OpenSink, type TransfersState, sendEntries } from "./transfer.ts";
import { type EncodedFrame, KeyframeRequests, VideoReceiver, parseVideoPacket } from "./video.ts";
import { KeysDown } from "./input.ts";
import { attachInput } from "./viewer-input.ts";

// How often the viewer tells the server the session is in use, and asks
// the Agent for its offer until the connection is up.
const ACTIVITY_INTERVAL_MS = 30_000;
const READY_INTERVAL_MS = 2_000;
// How long WebRTC may stay disconnected, and the video take to start,
// before the attempt fails.
const DISCONNECTED_GRACE_MS = 10_000;
const VIDEO_TIMEOUT_MS = 30_000;
// How long after the server couldn't be reached to resume the session the
// viewer tries again.
const RESUME_RETRY_MS = 3_000;
// How early the once-a-second health check may run: the connection's stats
// are fetched every check while the diagnostics show, every other one else.
const HEALTH_SLACK_MS = 250;
// How often the Agent is asked for its clock, for the latency estimates.
const CLOCK_PROBE_INTERVAL_MS = 1_000;
// KEYS_HELD_INTERVAL in the protocol.
const KEYS_HELD_INTERVAL_MS = 100;
// The most ICE candidates kept until the offer arrives.
const MAX_PENDING_CANDIDATES = 256;
// Pointer moves wait while more than this is waiting to be sent.
const MOVE_BUFFER_BYTES = 16 * 1024;
// A pasted copy is on its way to the device once its messages have left;
// the device's paste keys then wait a moment more for it to take the copy,
// and at most this long for the messages to leave.
const PASTE_SETTLE_MS = 60;
const PASTE_DRAIN_MS = 2_000;

export type SessionStatus =
  | { state: "starting" }
  | { state: "approval"; remainingSeconds: number; refuseUnanswered: boolean; receivedAt: number }
  | { state: "connecting" }
  | { state: "streaming" }
  | { state: "restarting"; restart: RestartMode; requestedAt: number }
  | { state: "reconnecting"; reason: ReconnectReason; since: number; retryAt: number | null; restart?: RestartMode }
  // `code` is the server's, when it refused to start the session.
  | { state: "ended"; message: string; byUser: boolean; code?: string };

export const SHORTCUT_KEYS = ["F8", "F9", "F10", "F11", "F12", "Off"] as const;
export type ShortcutKey = (typeof SHORTCUT_KEYS)[number];
export type ViewerShortcut = "diagnostics" | "nextDisplay";

// The technician's choices for the session, kept across reconnects. A null
// choice follows the company's policy. The last five are kept for the next
// session too.
export type SessionSettings = {
  quality: VideoQuality;
  preventIdleLock: boolean | null;
  clearClipboard: boolean | null;
  displayBorder: boolean | null;
  closeAction: SessionCloseAction;
  wallpaperHidden: boolean;
  remoteCursor: boolean;
  chroma: ChromaMode;
  headless: HeadlessResolution;
  syncClipboard: boolean;
  confirmDisconnect: boolean;
  shortcuts: Record<ViewerShortcut, ShortcutKey>;
};

// The Agent's controls over the device itself, known once it said.
export type Maintenance = { available: boolean; inputBlocked: boolean; blackedOut: boolean };

// What the page tells the technician until dismissed: something that went
// wrong, or how something they did turned out.
export type Notice = { text: string; problem: boolean };

const problemNotice = (text: string): Notice => ({ text, problem: true });

export type SessionSnapshot = {
  status: SessionStatus;
  bootstrap: SessionBootstrap | null;
  // What the session may do; a role change changes it as the session goes.
  grant: SessionGrant;
  platform: DevicePlatform | null;
  safeMode: boolean;
  displays: Display[];
  activeDisplayId: DisplayId | null;
  // The display the device's own pointer is on.
  agentPointerDisplay: DisplayId | null;
  videoSize: { width: number; height: number } | null;
  // The stream's format, as the Agent sends it.
  format: VideoFormat | null;
  // What this browser decodes.
  profiles: VideoProfile[];
  cursor: CursorShape;
  path: ConnectionPath | null;
  // The device is typing text it was sent.
  typing: boolean;
  // Why video waits while the console moves to another session, as when
  // someone signs in at the login screen: a passing state, not a problem.
  switching: string | null;
  // The other desktop whose user is being asked to accept the session.
  asking: DesktopAsking | null;
  settings: SessionSettings;
  idleMinutes: number | null;
  notice: Notice | null;
  maintenance: Maintenance;
  credentials: CredentialState | null;
  chat: ChatState;
  transfers: TransfersState;
  tools: ToolsSnapshot;
  // The device's sound plays; `audioFormats` empty when this browser can't.
  audio: boolean;
  audioFormats: AudioFormat[];
  recording: { active: boolean; startedAt: number | null };
  viewOnly: boolean;
  annotating: boolean;
  // Files are dragged over the screen.
  dragging: boolean;
  // The device's copy waits for a click before it reaches this computer's
  // clipboard.
  clipboardWaiting: boolean;
  // The diagnostics overlay's lines, while it shows.
  diagnostics: string[] | null;
};

type AttemptStats = {
  framesReceived: number;
  receiveRate: Rate;
  decodeRate: Rate;
  drawRate: Rate;
  bytesRate: Rate;
  network: NetworkStats | null;
};

type Attempt = {
  // Which connection of the session it is, counting from 1. The Agent
  // numbers its streams afresh on each, so a recording tells them apart by
  // this as well.
  number: number;
  bootstrap: SessionBootstrap;
  pc: RTCPeerConnection;
  ws: WebSocket | null;
  control: RTCDataChannel | null;
  // The channels the clipboard, files and chat use once open.
  services: Partial<Record<ServiceChannel, RTCDataChannel>>;
  // Every channel's state, for diagnostics.
  channels: Map<string, RTCDataChannel>;
  receiver: VideoReceiver;
  keyframes: KeyframeRequests;
  presenter: VideoPresenter;
  latency: Latency;
  // Each stream's format, by its ID.
  streams: Map<number, VideoFormat>;
  transfers: FileTransfers;
  clipboard: ClipboardReceiver;
  pendingCandidates: RTCIceCandidateInit[];
  remoteDescriptionSet: boolean;
  answeredReady: boolean;
  offerReceived: boolean;
  // WebRTC connected at some point in the attempt.
  connected: boolean;
  disconnectedSince: number | null;
  // When the wait for video began; the device's user answering a prompt
  // doesn't count.
  waitingSince: number;
  approvalSince: number | null;
  configurations: number;
  pendingMonitor: DisplayId | null;
  capabilitiesSent: boolean;
  presentedAt: number | null;
  // Frames drawn when the console last moved to another session; one more
  // means video is back.
  drawnAtSwitch: number;
  paused: boolean;
  pendingMove: { displayId: DisplayId; x: number; y: number } | null;
  keysDown: KeysDown;
  timers: number[];
  signalRetry: number | null;
  signalBackoff: Backoff;
  statsDue: number;
  stats: AttemptStats;
  finished: boolean;
  finish: (failure: Failure | null) => void;
};

const nowUs = () => performance.now() * 1_000;

// Redeems a handoff the website made, with this browser as the viewer. A
// refusal throws the server's RequestError, with its code.
export async function redeemHandoff(handoffToken: string): Promise<SessionBootstrap> {
  const response = await apiFetch("/v1/remote/handoffs/redeem", { method: "POST", headers: { Authorization: `Bearer ${handoffToken}` } });
  return parseBootstrap(await expectJson<unknown>(response, "The remote session couldn’t be started."));
}

const sessionPath = (bootstrap: SessionBootstrap, action: string) => `/v1/remote/sessions/${encodeURIComponent(bootstrap.session_id)}/${action}`;
const bearer = (bootstrap: SessionBootstrap) => ({ Authorization: `Bearer ${bootstrap.signaling_token}` });

/** The encoded picture's size, and the full size when it is scaled down. */
const streamSize = (format: VideoFormat) =>
  format.width === format.source_width && format.height === format.source_height
    ? `${format.width}×${format.height}`
    : `${format.width}×${format.height} of ${format.source_width}×${format.source_height}`;

// Ends the session on the server, also while the page unloads.
function endOnServer(bootstrap: SessionBootstrap) {
  void apiFetch(sessionPath(bootstrap, "end"), { method: "POST", keepalive: true, headers: bearer(bootstrap) }).catch(() => undefined);
}

const PREFERENCE = {
  headless: "remote.headless",
  syncClipboard: "remote.syncClipboard",
  confirmDisconnect: "remote.confirmDisconnect",
  diagnostics: "remote.diagnosticsKey",
  nextDisplay: "remote.nextDisplayKey",
};

const shortcutKey = (value: string | null, fallback: ShortcutKey): ShortcutKey =>
  SHORTCUT_KEYS.includes(value as ShortcutKey) ? (value as ShortcutKey) : fallback;

function headlessPreference(value: string | null): HeadlessResolution {
  const match = /^(\d+)x(\d+)$/u.exec(value ?? "");
  const width = Number(match?.[1]);
  const height = Number(match?.[2]);
  return match && width >= 640 && width <= 7680 && height >= 480 && height <= 4320 ? { width, height } : { width: 1280, height: 720 };
}

// The choices kept from earlier sessions.
function savedSettings(): SessionSettings {
  return {
    quality: { preset: "Auto", bandwidth_limit_bits_per_second: null },
    preventIdleLock: null,
    clearClipboard: null,
    displayBorder: null,
    closeAction: "no_action",
    wallpaperHidden: false,
    remoteCursor: true,
    chroma: "Yuv420",
    headless: headlessPreference(readPreference(PREFERENCE.headless)),
    syncClipboard: readPreference(PREFERENCE.syncClipboard) !== "off",
    confirmDisconnect: readPreference(PREFERENCE.confirmDisconnect) !== "off",
    shortcuts: {
      diagnostics: shortcutKey(readPreference(PREFERENCE.diagnostics), "F12"),
      nextDisplay: shortcutKey(readPreference(PREFERENCE.nextDisplay), "F8"),
    },
  };
}

const messageOf = (error: unknown, fallback: string) => (error instanceof Error && error.message ? error.message : fallback);

export type SessionOptions = {
  // Starts the session: makes a handoff and redeems it.
  open: () => Promise<SessionBootstrap>;
  // The device's name, for recordings and downloads.
  deviceName: string;
  videoKey: string | null;
};

export class RemoteSession {
  readonly #open: () => Promise<SessionBootstrap>;
  readonly #deviceName: string;
  readonly #videoKey: string | null;
  readonly #videoChoice: VideoChoice;
  readonly #listeners = new Set<() => void>();
  #snapshot: SessionSnapshot = {
    status: { state: "starting" },
    bootstrap: null,
    grant: VIEW_ONLY_GRANT,
    platform: null,
    safeMode: false,
    displays: [],
    activeDisplayId: null,
    agentPointerDisplay: null,
    videoSize: null,
    format: null,
    profiles: [],
    cursor: "Default",
    path: null,
    typing: false,
    switching: null,
    asking: null,
    settings: savedSettings(),
    idleMinutes: null,
    notice: null,
    maintenance: { available: false, inputBlocked: false, blackedOut: false },
    credentials: null,
    chat: EMPTY_CHAT,
    transfers: IDLE_TRANSFERS,
    tools: EMPTY_TOOLS,
    audio: false,
    audioFormats: [],
    recording: { active: false, startedAt: null },
    viewOnly: false,
    annotating: false,
    dragging: false,
    clipboardWaiting: false,
    diagnostics: null,
  };
  #started = false;
  #ended = false;
  #startedAt = performance.now();
  #bootstrap: SessionBootstrap | null = null;
  #certificate: RTCCertificate | null = null;
  #attempt: Attempt | null = null;
  #canvas: HTMLCanvasElement | null = null;
  #detachInput: (() => void) | null = null;
  #idle: IdleDisconnect | null = null;
  #idleTimer: number | null = null;
  #everPresented = false;
  #startupFailures = 0;
  #startupStarted = 0;
  #approvalWaitMs = 0;
  #backoff = new Backoff();
  // The first failure since the video last showed.
  #failingSince: number | null = null;
  // The display the technician last saw, to show again after a reconnect.
  #rememberedDisplay: DisplayId | null = null;
  #wake: (() => void) | null = null;
  readonly #tools: SessionTools;
  readonly #recorder: Recorder;
  // The connections made so far.
  #attempts = 0;
  #audioContext: AudioContext | null = null;
  #audio: RemoteAudio | null = null;
  // The copy both sides have, so it isn't sent again, and the device's copy
  // that still has to reach this computer's clipboard.
  #clipboardKnown: ClipboardContent | null = null;
  #clipboardPending: ClipboardContent | null = null;

  constructor(options: SessionOptions) {
    this.#open = options.open;
    this.#deviceName = options.deviceName;
    this.#videoKey = options.videoKey;
    this.#videoChoice = readVideoChoice(this.#videoKey);
    this.#snapshot.settings.quality = this.#videoChoice.quality;
    this.#snapshot.settings.chroma = this.#videoChoice.chroma;
    this.#tools = new SessionTools(() => this.#bootstrap, (tools) => this.#update({ tools }));
    this.#recorder = new Recorder({
      requestKeyframe: (streamId) => {
        const attempt = this.#attempt;
        if (attempt && attempt.keyframes.request(streamId, nowUs())) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
      },
      onChange: () => this.#recordingChanged(),
    });
  }

  readonly subscribe = (listener: () => void) => {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  };

  readonly getSnapshot = () => this.#snapshot;

  get snapshot() {
    return this.#snapshot;
  }

  // The toolbox and stored credentials.
  get tools() {
    return this.#tools;
  }

  start() {
    if (this.#started) return;
    this.#started = true;
    document.addEventListener("visibilitychange", this.#onVisibility);
    window.addEventListener("focus", this.#onFocus);
    void this.#run();
  }

  // The canvas the video is drawn on and input comes from.
  attachCanvas(canvas: HTMLCanvasElement | null) {
    if (canvas === this.#canvas) return;
    this.#canvas = canvas;
    this.#attempt?.presenter.attach(canvas);
    this.#attachInput();
  }

  // Listens to the canvas again, which lets go of whatever is held.
  #attachInput() {
    this.#detachInput?.();
    this.#detachInput = null;
    const canvas = this.#canvas;
    if (!canvas) return;
    this.#detachInput = attachInput(canvas, {
      displayId: () => (this.#attempt?.presentedAt != null ? this.#snapshot.activeDisplayId : null),
      videoSize: () => this.#snapshot.videoSize,
      viewOnly: () => this.#snapshot.viewOnly || !this.#snapshot.grant.control,
      annotating: () => this.#snapshot.annotating,
      platform: () => this.#snapshot.platform,
      send: (input, automatic) => this.#input(input, automatic),
      move: (displayId, x, y) => this.#move(displayId, x, y),
      annotate: (annotation) => this.annotate(annotation),
      takesPaste: () => this.#sendsClipboard(),
      paste: (data, displayId) => this.#paste(data, displayId),
      drop: (data, displayId, x, y) => this.#drop(data, displayId, x, y),
      dragging: (files) => {
        const dragging = files && this.#snapshot.grant.files_to_device;
        if (dragging !== this.#snapshot.dragging) this.#update({ dragging });
      },
      gesture: () => this.#onGesture(),
      shortcut: (code) => this.#shortcut(code),
    });
  }

  // Ends the session, as the technician asked.
  end() {
    if (this.#ended) return;
    this.#ended = true;
    const attempt = this.#attempt;
    // At once on the server; the request below covers a lost socket.
    if (attempt) this.#signal(attempt, { type: "end_session" });
    if (this.#bootstrap) endOnServer(this.#bootstrap);
    this.#close(null);
    this.#wake?.();
    this.#update({ status: { state: "ended", message: "You ended the session.", byUser: true }, switching: null });
    this.#dispose();
  }

  // Skips the wait before the next reconnect.
  retryNow() {
    this.#wake?.();
  }

  selectDisplay(displayId: DisplayId) {
    if (this.#attempt && this.#control({ SelectDisplay: { display_id: displayId } })) {
      this.#attempt.pendingMonitor = consoleMonitor(this.#snapshot.displays, displayId);
    }
  }

  // Shows the next of the desktop's displays.
  nextDisplay() {
    const { displays, activeDisplayId } = this.#snapshot;
    const active = displays.find((display) => display.id === activeDisplayId);
    if (!active) return;
    const same = displayChoices(displays.filter((display) => JSON.stringify(display.session) === JSON.stringify(active.session)));
    if (same.length < 2) return;
    const index = same.findIndex((choice) => choice.id === activeDisplayId);
    this.selectDisplay(same[(index + 1) % same.length].id);
  }

  setQuality(preset: QualityPreset) {
    this.#chooseQuality({ ...this.#snapshot.settings.quality, preset });
  }

  // Keeps video under `limit` bits a second; null removes the limit.
  setBandwidthLimit(limit: number | null) {
    this.#chooseQuality({ ...this.#snapshot.settings.quality, bandwidth_limit_bits_per_second: limit });
  }

  #chooseQuality(quality: VideoQuality) {
    this.#updateSettings({ quality });
    this.#videoChoice.quality = quality;
    saveVideoChoice(this.#videoKey, this.#videoChoice);
    this.#control({ SetQuality: { quality } });
  }

  setChroma(chroma: ChromaMode) {
    this.#updateSettings({ chroma });
    this.#videoChoice.chroma = chroma;
    saveVideoChoice(this.#videoKey, this.#videoChoice);
    this.#control({ SetChroma: { mode: chroma } });
  }

  setHeadlessResolution(resolution: HeadlessResolution) {
    this.#updateSettings({ headless: resolution });
    writePreference(PREFERENCE.headless, `${resolution.width}x${resolution.height}`);
    this.#control({ SetHeadlessResolution: { resolution } });
  }

  sendSecureAttention() {
    this.#control("SendSecureAttention");
  }

  // Has the device type `text`, as if on its keyboard.
  typeText(text: string): boolean {
    const problem = typedTextProblem(text);
    const displayId = this.#snapshot.activeDisplayId;
    if (problem || displayId === null) {
      this.#update({ notice: problemNotice(problem ?? "The device’s display isn’t showing yet.") });
      return false;
    }
    this.#update({ notice: null });
    return this.#control({ Input: { TypeText: { display_id: displayId, text } } });
  }

  stopTyping() {
    this.#control("StopTyping");
  }

  dismissNotice() {
    this.#update({ notice: null });
  }

  setIdleMinutes(minutes: number | null) {
    if (!this.#idle) return;
    this.#idle.choose(minutes, Date.now());
    this.#update({ idleMinutes: this.#idle.minutes });
  }

  setPreventIdleLock(enabled: boolean) {
    this.#updateSettings({ preventIdleLock: enabled });
    this.#control({ SetPreventIdleLock: { enabled } });
  }

  setClearClipboard(enabled: boolean) {
    this.#updateSettings({ clearClipboard: enabled });
    this.#control({ SetClearClipboardOnClose: { enabled } });
  }

  setDisplayBorder(enabled: boolean) {
    this.#updateSettings({ displayBorder: enabled });
    this.#control({ SetDisplayBorder: { enabled } });
  }

  setCloseAction(action: SessionCloseAction) {
    this.#updateSettings({ closeAction: action });
    this.#control({ SetSessionCloseAction: { action } });
  }

  setWallpaperHidden(hidden: boolean) {
    this.#updateSettings({ wallpaperHidden: hidden });
    this.#control({ SetWallpaperHidden: { hidden } });
  }

  setRemoteCursor(enabled: boolean) {
    this.#updateSettings({ remoteCursor: enabled });
    this.#control({ SetCursorCapture: { enabled } });
  }

  setConfirmDisconnect(enabled: boolean) {
    this.#updateSettings({ confirmDisconnect: enabled });
    writePreference(PREFERENCE.confirmDisconnect, enabled ? null : "off");
  }

  setShortcut(shortcut: ViewerShortcut, key: ShortcutKey) {
    const shortcuts = { ...this.#snapshot.settings.shortcuts, [shortcut]: key };
    // A key does one thing.
    const other: ViewerShortcut = shortcut === "diagnostics" ? "nextDisplay" : "diagnostics";
    if (key !== "Off" && shortcuts[other] === key) shortcuts[other] = "Off";
    this.#updateSettings({ shortcuts });
    writePreference(PREFERENCE.diagnostics, shortcuts.diagnostics);
    writePreference(PREFERENCE.nextDisplay, shortcuts.nextDisplay);
  }

  #shortcut(code: string): boolean {
    const { shortcuts } = this.#snapshot.settings;
    if (code === shortcuts.diagnostics) {
      this.toggleDiagnostics();
      return true;
    }
    if (code === shortcuts.nextDisplay) {
      this.nextDisplay();
      return true;
    }
    return false;
  }

  // Stops sending, or sends again, the technician's keyboard and mouse.
  setViewOnly(viewOnly: boolean) {
    this.#update({ viewOnly });
    // Lets go of anything held on the device.
    if (viewOnly) this.#attachInput();
  }

  // Draws on the device's screen with the pointer; stopping erases the
  // drawing.
  setAnnotating(annotating: boolean) {
    if (annotating === this.#snapshot.annotating) return;
    this.#update({ annotating });
    if (!annotating) this.annotate("Clear");
  }

  annotate(annotation: Annotation) {
    this.#control({ Annotate: annotation });
  }

  // Blocks the keyboard and mouse at the device, so only the technician's
  // input reaches it.
  setAgentInputBlocked(blocked: boolean) {
    this.#control({ SetAgentInputBlocked: { blocked } });
  }

  // Turns the device's screens black for the person there.
  setBlackout(enabled: boolean) {
    this.#control({ SetBlackout: { enabled } });
  }

  promptForCredentials() {
    this.#control("PromptForCredentials");
  }

  autofillCredentials() {
    this.#control("AutofillCredentials");
  }

  forgetCredentials() {
    this.#control("ForgetCredentials");
  }

  restart(safeMode: boolean) {
    if (this.#snapshot.status.state !== "streaming") return;
    if (!this.#control({ Restart: { safe_mode: safeMode } })) {
      this.#update({ notice: problemNotice("The restart request couldn’t be sent. Check the connection and try again.") });
      return;
    }
    this.#backoff.reset();
    const restart = safeMode ? "safe" : "normal";
    this.#update({ status: { state: "restarting", restart, requestedAt: performance.now() } });
  }

  // After a requested reboot the old peer cannot recover. The device's
  // presence can tell us it has gone away well before ICE times out.
  deviceOffline() {
    const attempt = this.#attempt;
    if (attempt && this.#snapshot.status.state === "restarting") {
      this.#fail(attempt, { kind: "peer_failed", connected: attempt.connected });
    }
  }

  // Plays the device's sound, or stops. Called in the click that asked, as
  // browsers start sound only then.
  setAudio(on: boolean) {
    const formats = this.#snapshot.audioFormats;
    if (on && formats.length === 0) return;
    if (on) {
      this.#audioContext ??= new AudioContext({ latencyHint: "interactive" });
      void this.#audioContext.resume();
      this.#audio ??= new RemoteAudio(this.#audioContext);
    } else {
      this.#audio?.close();
      this.#audio = null;
      void this.#audioContext?.suspend();
    }
    this.#update({ audio: on });
    this.#control({ SetAudio: { enabled: on, formats } });
  }

  // Records the session's video until called again, then downloads it.
  async toggleRecording() {
    if (this.#recorder.active) {
      await this.#stopRecording();
      return;
    }
    try {
      await this.#recorder.start(this.#deviceName);
    } catch (error) {
      this.#update({ notice: problemNotice(`Could not start recording: ${messageOf(error, "the browser refused")}`) });
      return;
    }
    this.#control({ SetRecording: { enabled: true } });
    const attempt = this.#attempt;
    if (attempt) {
      // A hidden page records too.
      this.#onVisibility();
      const streamId = attempt.receiver.streamId;
      if (streamId !== null && attempt.keyframes.request(streamId, nowUs())) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
    }
  }

  async #stopRecording() {
    if (!this.#recorder.active) return;
    const outcome = await this.#recorder.stop();
    const attempt = this.#attempt;
    if (attempt) this.#send(attempt, { SetRecording: { enabled: false } });
    this.#onVisibility();
    if (outcome) this.#update({ notice: outcome });
  }

  #recordingChanged() {
    this.#update({ recording: { active: this.#recorder.active, startedAt: this.#recorder.startedAt } });
    // Storage that failed stops the recording, which saves what it has.
    if (this.#recorder.failed) void this.#stopRecording();
  }

  sendChat(text: string): boolean {
    const problem = chatTextProblem(text);
    const attempt = this.#attempt;
    if (problem || !attempt || !this.#snapshot.chat.available) return false;
    this.#idle?.noteActivity(Date.now());
    if (!this.#sendService(attempt, CHAT_CHANNEL, { Chat: { text } })) return false;
    this.#update({ chat: appendMessage(this.#snapshot.chat, true, text, Date.now()) });
    return true;
  }

  setChatOpen(open: boolean) {
    this.#update({ chat: { ...this.#snapshot.chat, open, unread: open ? 0 : this.#snapshot.chat.unread } });
  }

  // Sends files and folders the technician chose to the device's Documents.
  sendFiles(picked: Picked) {
    this.#queueFiles(picked, "Documents");
  }

  #queueFiles(picked: Picked, destination: Parameters<FileTransfers["enqueue"]>[1]) {
    const attempt = this.#attempt;
    if (!attempt) return;
    if (!this.#snapshot.grant.files_to_device) {
      this.#update({ notice: problemNotice(`${DENIED.files_to_device}.`) });
      return;
    }
    this.#idle?.noteActivity(Date.now());
    try {
      attempt.transfers.enqueue(sendEntries(picked.files, picked.folders), destination);
    } catch (error) {
      this.#update({ notice: problemNotice(`The files can’t be sent: ${messageOf(error, "they can’t be read")}.`) });
    }
  }

  // Asks the device for files: it opens a file picker on its screen. Called
  // in the click that asked, as a browser asks where to save only then.
  async receiveFiles() {
    const attempt = this.#attempt;
    if (!attempt) return;
    this.#idle?.noteActivity(Date.now());
    let open: OpenSink;
    if (canChooseFolder()) {
      let folder: FileSystemDirectoryHandle | null;
      try {
        folder = await chooseFolder();
      } catch (error) {
        this.#update({ notice: problemNotice(`The browser didn’t open a folder to save into: ${messageOf(error, "it refused")}.`) });
        return;
      }
      if (!folder) return;
      open = async () => folderSink(folder);
    } else {
      const archive = `${this.#deviceName.replace(/[\\/:*?"<>|]+/gu, " ").trim() || "Device"} files.zip`;
      open = () => downloadSink(archive);
    }
    if (this.#attempt === attempt) attempt.transfers.requestPick(open);
  }

  stopSending() {
    this.#attempt?.transfers.stopSending();
  }

  setClipboardSync(enabled: boolean) {
    this.#updateSettings({ syncClipboard: enabled });
    writePreference(PREFERENCE.syncClipboard, enabled ? null : "off");
    if (!enabled) {
      this.#clipboardPending = null;
      this.#update({ clipboardWaiting: false });
    } else {
      void this.#readClipboard();
    }
  }

  toggleDiagnostics() {
    const open = this.#snapshot.diagnostics === null;
    this.#update({ diagnostics: open ? ["Collecting…"] : null });
    if (open && this.#attempt) this.#attempt.statsDue = 0;
  }

  #update(change: Partial<SessionSnapshot>) {
    this.#snapshot = { ...this.#snapshot, ...change };
    for (const listener of this.#listeners) listener();
  }

  #updateSettings(change: Partial<SessionSettings>) {
    this.#update({ settings: { ...this.#snapshot.settings, ...change } });
  }

  #dispose() {
    document.removeEventListener("visibilitychange", this.#onVisibility);
    window.removeEventListener("focus", this.#onFocus);
    if (this.#idleTimer !== null) window.clearInterval(this.#idleTimer);
    this.#idleTimer = null;
    this.#detachInput?.();
    this.#detachInput = null;
    this.#tools.close();
    this.#audio?.close();
    this.#audio = null;
    void this.#audioContext?.close().catch(() => undefined);
    this.#audioContext = null;
    // The recording keeps what it has.
    void this.#stopRecording();
  }

  // Stops for good after `failure`, telling the server, unless the session
  // is another socket's now.
  #stop(failure: Failure) {
    if (this.#ended) return;
    this.#ended = true;
    if (this.#bootstrap && failure.kind !== "superseded") endOnServer(this.#bootstrap);
    this.#close(null);
    this.#update({ status: { state: "ended", message: failureText(failure), byUser: false }, switching: null });
    this.#dispose();
  }

  async #run() {
    let bootstrap: SessionBootstrap;
    try {
      const [opened, certificate, profiles, audioFormats] = await Promise.all([this.#open(), viewerCertificate(), decodableProfiles(), playableFormats()]);
      bootstrap = opened;
      this.#certificate = certificate;
      this.#update({ profiles, audioFormats });
    } catch (error) {
      if (this.#ended) return;
      this.#ended = true;
      const code = error instanceof Error && "code" in error && typeof error.code === "string" ? error.code : undefined;
      const message = error instanceof Error && error.message ? error.message : "The remote session couldn’t be started.";
      this.#update({ status: { state: "ended", message, byUser: false, ...(code ? { code } : {}) } });
      this.#dispose();
      return;
    }
    this.#bootstrap = bootstrap;
    if (this.#ended) {
      endOnServer(bootstrap);
      return;
    }
    const idle = new IdleDisconnect(bootstrap.idle_disconnect, Date.now());
    this.#idle = idle;
    this.#idleTimer = window.setInterval(() => {
      const minutes = idle.expired(Date.now());
      if (minutes !== null) this.#stop({ kind: "idle", minutes });
    }, 1_000);
    this.#update({ bootstrap, grant: bootstrap.grant, idleMinutes: idle.minutes, status: { state: "connecting" } });
    this.#startupStarted = performance.now();
    while (!this.#ended) {
      const failure = await this.#connect(bootstrap);
      if (failure === null || this.#ended) return;
      if (!this.#everPresented) this.#startupFailures += 1;
      const elapsed = performance.now() - this.#startupStarted - this.#approvalWaitMs;
      if (disposition(failure, this.#everPresented, this.#startupFailures, elapsed) !== "retry") {
        this.#stop(failure);
        return;
      }
      const presentedAt = this.#attempt?.presentedAt;
      if (presentedAt != null && performance.now() - presentedAt >= STABLE_CONNECTION_MS) this.#backoff.reset();
      const delay = this.#backoff.delay();
      this.#failingSince ??= Date.now();
      const previous = this.#snapshot.status;
      const restart = "restart" in previous ? previous.restart : undefined;
      let reconnecting = { state: "reconnecting", reason: reconnectReason(failure), since: this.#failingSince, restart } as const;
      this.#update({ status: { ...reconnecting, retryAt: null }, path: null, switching: null, asking: null });
      // Until the server is reached, neither is the device through it.
      let resumed = await resume(bootstrap);
      while (!this.#ended && "unreachable" in resumed) {
        reconnecting = { ...reconnecting, reason: "server_lost" };
        this.#update({ status: { ...reconnecting, retryAt: Date.now() + RESUME_RETRY_MS } });
        await this.#sleep(RESUME_RETRY_MS);
        if (this.#ended) return;
        this.#update({ status: { ...reconnecting, retryAt: null } });
        resumed = await resume(bootstrap);
      }
      if (this.#ended || "unreachable" in resumed) return;
      if ("ended" in resumed) {
        this.#stop(resumed.ended);
        return;
      }
      if ("bootstrap" in resumed) {
        if (reconnecting.reason === "server_lost") reconnecting = { ...reconnecting, reason: "interrupted" };
        bootstrap = resumed.bootstrap;
        this.#bootstrap = resumed.bootstrap;
        this.#grantChanged(resumed.bootstrap.grant);
      } else if (resumed.reason) {
        reconnecting = { ...reconnecting, reason: resumed.reason };
      }
      // Gives the Agent time to start its side again.
      this.#update({ status: { ...reconnecting, retryAt: Date.now() + delay } });
      await this.#sleep(delay);
      if (!this.#ended) this.#update({ status: { ...reconnecting, retryAt: null } });
    }
  }

  // A role change let the session do more or less.
  #grantChanged(grant: SessionGrant) {
    const notice = grantChangeNotice(this.#snapshot.grant, grant);
    if (notice === null) return;
    this.#update({ grant, notice: { text: notice, problem: false } });
    // Lets go of anything held, and of a copy that may no longer go.
    this.#attachInput();
    if (!grant.clipboard_from_device) {
      this.#clipboardPending = null;
      this.#update({ clipboardWaiting: false });
    }
  }

  // Whether what is copied on this computer goes to the device, and what is
  // copied there comes here.
  #sendsClipboard() {
    return this.#snapshot.settings.syncClipboard && this.#snapshot.grant.clipboard_to_device;
  }

  #takesClipboard() {
    return this.#snapshot.settings.syncClipboard && this.#snapshot.grant.clipboard_from_device;
  }

  #sleep(ms: number) {
    return new Promise<void>((resolve) => {
      const done = () => {
        window.clearTimeout(timer);
        window.removeEventListener("online", done);
        this.#wake = null;
        resolve();
      };
      const timer = window.setTimeout(done, ms);
      window.addEventListener("online", done);
      this.#wake = done;
    });
  }

  // One attempt: resolves with why it failed, or null once ended.
  #connect(bootstrap: SessionBootstrap): Promise<Failure | null> {
    let pc: RTCPeerConnection;
    try {
      pc = new RTCPeerConnection({
        iceServers: bootstrap.ice_servers.map((server) => ({ urls: server.urls, username: server.username, credential: server.credential })),
        ...(this.#certificate ? { certificates: [this.#certificate] } : {}),
      });
    } catch (error) {
      // A configuration this browser refuses, which trying again won't change.
      const detail = error instanceof Error ? error.message : String(error);
      return Promise.resolve({ kind: "unsupported", message: `The browser couldn’t start a connection to the device: ${detail}` });
    }
    this.#attempts += 1;
    const number = this.#attempts;
    return new Promise((resolve) => {
      const attempt: Attempt = {
        number,
        bootstrap,
        pc,
        ws: null,
        control: null,
        services: {},
        channels: new Map(),
        receiver: new VideoReceiver(),
        keyframes: new KeyframeRequests(),
        presenter: new VideoPresenter({
          onSize: (width, height) => this.#presented(attempt, width, height),
          onDrawn: (timing) => attempt.latency.frameDrawn(timing),
          onNeedKeyframe: () => {
            attempt.receiver.markLoss();
            this.#requestKeyframe(attempt);
          },
          onProfileRejected: (profile, reason) => this.#send(attempt, { VideoProfileRejected: { profile, reason } }),
          onUnsupported: (message) => this.#fail(attempt, { kind: "unsupported", message }),
          onFailed: (message) => this.#fail(attempt, { kind: "video_failed", message }),
        }),
        latency: new Latency(),
        streams: new Map(),
        transfers: new FileTransfers({
          send: (message) => {
            this.#sendService(attempt, FILE_CHANNEL, { FileTransfer: message });
          },
          clipboardSync: () => this.#takesClipboard(),
          onChange: (transfers) => {
            if (this.#attempt === attempt) this.#update({ transfers });
          },
        }),
        clipboard: new ClipboardReceiver(),
        pendingCandidates: [],
        remoteDescriptionSet: false,
        answeredReady: false,
        offerReceived: false,
        connected: false,
        disconnectedSince: null,
        waitingSince: performance.now(),
        approvalSince: null,
        configurations: 0,
        pendingMonitor: null,
        capabilitiesSent: false,
        presentedAt: null,
        drawnAtSwitch: 0,
        paused: false,
        pendingMove: null,
        keysDown: new KeysDown(),
        timers: [],
        signalRetry: null,
        signalBackoff: new Backoff(),
        statsDue: 0,
        stats: { framesReceived: 0, receiveRate: new Rate(), decodeRate: new Rate(), drawRate: new Rate(), bytesRate: new Rate(), network: null },
        finished: false,
        finish: resolve,
      };
      this.#attempt = attempt;
      // What the Agent says of the device comes again on this connection.
      this.#update({
        transfers: attempt.transfers.state,
        maintenance: { available: false, inputBlocked: false, blackedOut: false },
        credentials: null,
        agentPointerDisplay: null,
        switching: null,
        chat: { ...this.#snapshot.chat, available: false },
      });
      attempt.presenter.attach(this.#canvas);
      pc.onicecandidate = (event) => {
        if (!event.candidate) this.#signal(attempt, { type: "ice_complete" });
        else if (event.candidate.candidate) this.#signal(attempt, candidateSignal(event.candidate));
      };
      pc.onconnectionstatechange = () => this.#peerState(attempt);
      pc.ondatachannel = (event) => this.#channel(attempt, event.channel);
      this.#openSignaling(attempt, true);
      attempt.timers.push(
        window.setInterval(() => this.#pollVideo(attempt), 50),
        window.setInterval(() => this.#checkHealth(attempt), 1_000),
        window.setInterval(() => {
          if (attempt.keysDown.any) this.#send(attempt, "KeysHeld");
        }, KEYS_HELD_INTERVAL_MS),
        window.setInterval(() => this.#send(attempt, { ClockSync: { Probe: { sent_us: Math.floor(nowUs()) } } }), CLOCK_PROBE_INTERVAL_MS),
        window.setInterval(() => this.#signal(attempt, { type: "activity" }), ACTIVITY_INTERVAL_MS),
        window.setInterval(() => {
          if (!attempt.connected) this.#signal(attempt, { type: "ready" });
        }, READY_INTERVAL_MS),
      );
    });
  }

  #fail(attempt: Attempt, failure: Failure) {
    if (attempt.finished || this.#attempt !== attempt) return;
    this.#close(failure);
  }

  // Closes the current attempt, resolving it with `failure`.
  #close(failure: Failure | null) {
    const attempt = this.#attempt;
    if (!attempt || attempt.finished) return;
    attempt.finished = true;
    for (const timer of attempt.timers) window.clearInterval(timer);
    if (attempt.signalRetry !== null) window.clearTimeout(attempt.signalRetry);
    attempt.ws?.close(1000);
    attempt.ws = null;
    attempt.transfers.close(failure ? "the connection to the device was lost" : "the session ended");
    attempt.pc.close();
    attempt.presenter.close();
    attempt.control = null;
    attempt.services = {};
    attempt.finish(failure);
  }

  #openSignaling(attempt: Attempt, first: boolean) {
    const ws = new WebSocket(signalSocketUrl(window.location, attempt.bootstrap.session_id), signalProtocols(attempt.bootstrap.signaling_token));
    attempt.ws = ws;
    ws.onopen = () => {
      if (attempt.ws !== ws) return;
      attempt.signalBackoff.reset();
      if (first) this.#signal(attempt, { type: "ready" });
      this.#signal(attempt, { type: "activity" });
    };
    ws.onmessage = (event) => {
      if (attempt.ws !== ws || typeof event.data !== "string") return;
      const signal = parseSignal(event.data);
      if (signal) void this.#onSignal(attempt, signal);
    };
    ws.onclose = (event) => {
      if (attempt.ws !== ws || attempt.finished) return;
      attempt.ws = null;
      if (SESSION_ENDED_CLOSE_CODES.includes(event.code)) {
        this.#fail(attempt, { kind: "ended", reason: event.reason });
      } else if (event.code === SUPERSEDED_CLOSE_CODE) {
        this.#fail(attempt, { kind: "superseded" });
      } else if (!attempt.connected) {
        this.#fail(attempt, { kind: "signaling_lost" });
      } else {
        // The session no longer depends on signaling, but the activity
        // that keeps it alive goes there.
        attempt.signalRetry = window.setTimeout(() => {
          attempt.signalRetry = null;
          if (!attempt.finished) this.#openSignaling(attempt, false);
        }, attempt.signalBackoff.delay());
      }
    };
  }

  #signal(attempt: Attempt, signal: OutgoingSignal) {
    if (attempt.ws?.readyState === WebSocket.OPEN) attempt.ws.send(JSON.stringify(signal));
  }

  async #onSignal(attempt: Attempt, signal: Signal) {
    switch (signal.type) {
      case "ready":
        // The viewer may have sent its first Ready before the Agent joined.
        // Reply once, without waiting for the periodic negotiation retry.
        if (!attempt.offerReceived && !attempt.answeredReady) {
          attempt.answeredReady = true;
          this.#signal(attempt, { type: "ready" });
        }
        break;
      case "offer":
        await this.#answer(attempt, signal.sdp);
        break;
      case "ice_candidate": {
        const candidate = candidateInit(signal);
        if (attempt.remoteDescriptionSet) {
          // A candidate the browser can't use is one fewer path, not a failure.
          await attempt.pc.addIceCandidate(candidate).catch(() => undefined);
        } else if (attempt.pendingCandidates.length < MAX_PENDING_CANDIDATES) {
          attempt.pendingCandidates.push(candidate);
        }
        break;
      }
      case "awaiting_approval":
        if (attempt.offerReceived) break;
        attempt.approvalSince ??= performance.now();
        // The wait for video starts once the device's user answers.
        attempt.waitingSince = performance.now();
        this.#update({ status: { state: "approval", remainingSeconds: signal.remaining_seconds, refuseUnanswered: signal.refuse_unanswered, receivedAt: Date.now() } });
        break;
      case "peer_left":
        this.#fail(attempt, { kind: "agent_left" });
        break;
      case "error":
        this.#fail(attempt, { kind: "agent", message: signal.message, ...(signal.code ? { code: signal.code } : {}) });
        break;
      case "ice_complete":
        break;
    }
  }

  async #answer(attempt: Attempt, sdp: string) {
    // The Agent offers once an attempt; WebRTC can't take another.
    if (attempt.offerReceived) return;
    attempt.offerReceived = true;
    if (attempt.approvalSince !== null) {
      this.#approvalWaitMs += performance.now() - attempt.approvalSince;
      attempt.approvalSince = null;
      attempt.waitingSince = performance.now();
    }
    if (this.#snapshot.status.state === "approval") this.#update({ status: { state: "connecting" } });
    try {
      await attempt.pc.setRemoteDescription({ type: "offer", sdp });
      attempt.remoteDescriptionSet = true;
      for (const candidate of attempt.pendingCandidates.splice(0)) await attempt.pc.addIceCandidate(candidate).catch(() => undefined);
      await attempt.pc.setLocalDescription(await attempt.pc.createAnswer());
      const answer = attempt.pc.localDescription;
      if (!answer) throw new Error("the browser kept no answer");
      this.#signal(attempt, { type: "answer", sdp: answer.sdp });
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      this.#fail(attempt, { kind: "agent", message: `the browser couldn’t take the device’s connection: ${detail}` });
    }
  }

  #peerState(attempt: Attempt) {
    if (attempt.finished) return;
    switch (attempt.pc.connectionState) {
      case "connected":
        if (!attempt.connected) {
          attempt.connected = true;
          this.#signal(attempt, { type: "activity" });
        }
        attempt.disconnectedSince = null;
        break;
      case "disconnected":
        attempt.disconnectedSince ??= performance.now();
        this.deviceOffline();
        break;
      case "failed":
      case "closed":
        this.#fail(attempt, { kind: "peer_failed", connected: attempt.connected });
        break;
      default:
        break;
    }
  }

  #checkHealth(attempt: Attempt) {
    const now = performance.now();
    const status = this.#snapshot.status;
    if (status.state === "restarting" && now - status.requestedAt >= 60_000) {
      // The device stayed connected without reporting a restart or error.
      this.#update({ status: { state: "streaming" }, notice: problemNotice("The device is still connected. Check whether it restarted before trying again.") });
    }
    if (attempt.disconnectedSince !== null && now - attempt.disconnectedSince >= DISCONNECTED_GRACE_MS) {
      this.#fail(attempt, { kind: "peer_failed", connected: attempt.connected });
      return;
    }
    if (attempt.presentedAt === null && attempt.approvalSince === null && now - attempt.waitingSince >= VIDEO_TIMEOUT_MS) {
      this.#fail(attempt, { kind: "no_video", offerReceived: attempt.offerReceived, connected: attempt.connected });
      return;
    }
    const diagnostics = this.#snapshot.diagnostics !== null;
    if (attempt.connected && now >= attempt.statsDue) {
      // This check runs about every second, sometimes a little early.
      attempt.statsDue = now + (diagnostics ? 1_000 : 2_000) - HEALTH_SLACK_MS;
      void attempt.pc.getStats().then(
        (report) => {
          if (this.#attempt !== attempt || attempt.finished) return;
          const reports = [...report.values()] as Record<string, unknown>[];
          const path = connectionPath(reports);
          if (path !== this.#snapshot.path) this.#update({ path });
          attempt.stats.network = networkStats(reports, attempt.pc.connectionState);
          if (this.#snapshot.diagnostics !== null) this.#showDiagnostics(attempt);
        },
        () => undefined,
      );
    } else if (diagnostics && !attempt.connected) {
      this.#showDiagnostics(attempt);
    }
  }

  #showDiagnostics(attempt: Attempt) {
    const now = performance.now();
    const { stats, presenter } = attempt;
    const assembler = attempt.receiver.assembler.stats;
    const format = this.#snapshot.format;
    const display = this.#snapshot.displays.find((candidate) => candidate.id === this.#snapshot.activeDisplayId);
    const bytesPerSecond = stats.bytesRate.update(now, stats.network?.bytes ?? 0);
    const audio = this.#audio?.stats();
    this.#update({
      diagnostics: diagnosticsLines({
        sessionId: attempt.bootstrap.session_id,
        uptimeMs: now - this.#startedAt,
        network: stats.network ?? { state: attempt.pc.connectionState, local: null, remote: null, rttMs: null, availableBps: null, bytes: 0, packets: 0 },
        receiveBps: bytesPerSecond === null ? null : bytesPerSecond * 8,
        channels: [...attempt.channels].map(([label, channel]) => `${label.replace(/^meshrmm-/u, "")}=${channel.readyState}`).join(" ") || "none",
        display: display ? `${display.name} ${display.width}×${display.height}` : "--",
        stream: format ? `${streamSize(format)} @ ${format.frames_per_second} fps, ${(format.bitrate_bits_per_second / 1_000_000).toFixed(1)} Mbps` : "--",
        codec: presenter.stats.codec ?? "--",
        fps: {
          receive: stats.receiveRate.update(now, stats.framesReceived),
          decode: stats.decodeRate.update(now, presenter.stats.decoded),
          draw: stats.drawRate.update(now, presenter.stats.drawn),
        },
        frames: { received: stats.framesReceived, drawn: presenter.stats.drawn },
        drops: { incomplete: assembler.incompleteDropped, stale: assembler.stalePackets, skipped: presenter.stats.skipped, restarts: presenter.stats.restarts },
        packets: { duplicate: assembler.duplicatePackets, invalid: assembler.invalidPackets },
        latency: attempt.latency.report(nowUs()),
        audio: !this.#snapshot.audio || !audio
          ? "off"
          : `${audio.format ?? "waiting"}, ${audio.leadMs.toFixed(0)} ms buffered (target ${audio.targetMs.toFixed(0)} ms), underruns=${audio.underruns} dropped=${audio.dropped}`,
      }),
    });
  }

  #channel(attempt: Attempt, channel: RTCDataChannel) {
    if (attempt.finished) return;
    channel.binaryType = "arraybuffer";
    attempt.channels.set(channel.label, channel);
    if (channel.label === CONTROL_CHANNEL) {
      attempt.control = channel;
      channel.bufferedAmountLowThreshold = MOVE_BUFFER_BYTES;
      channel.onmessage = (event) => this.#onControl(attempt, event.data);
      channel.onbufferedamountlow = () => this.#flushMove(attempt);
      channel.onclose = () => this.#fail(attempt, { kind: "control_closed" });
    } else if (channel.label === VIDEO_CHANNEL) {
      channel.onmessage = (event) => this.#onVideo(attempt, event.data);
    } else if (channel.label === AUDIO_PCM_CHANNEL) {
      channel.onmessage = (event) => {
        if (!attempt.finished && event.data instanceof ArrayBuffer) this.#audio?.pcm(new Uint8Array(event.data));
      };
    } else if (channel.label === AUDIO_OPUS_CHANNEL) {
      channel.onmessage = (event) => {
        if (!attempt.finished && event.data instanceof ArrayBuffer) this.#audio?.opus(new Uint8Array(event.data));
      };
    } else if ((SERVICE_CHANNELS as readonly string[]).includes(channel.label)) {
      this.#serviceChannel(attempt, channel, channel.label as ServiceChannel);
    }
  }

  // A channel of its own for the clipboard, files or chat. Each side says
  // it is ready on it; until the Agent hears so, it uses the control
  // channel, and messages are taken from either.
  #serviceChannel(attempt: Attempt, channel: RTCDataChannel, label: ServiceChannel) {
    channel.onmessage = (event) => this.#onServiceData(attempt, event.data);
    const opened = () => {
      if (attempt.finished || attempt.services[label] === channel) return;
      attempt.services[label] = channel;
      channel.send(encodeMessage("ServiceChannelReady"));
      if (label === FILE_CHANNEL) attempt.transfers.opened();
      else if (label === CHAT_CHANNEL) channel.send(encodeMessage("ChatAvailable"));
      else void this.#readClipboard();
    };
    channel.onclose = () => {
      if (attempt.services[label] === channel) delete attempt.services[label];
    };
    if (channel.readyState === "open") opened();
    else channel.onopen = opened;
  }

  #onServiceData(attempt: Attempt, data: unknown) {
    if (attempt.finished || !(data instanceof ArrayBuffer)) return;
    let message: SessionMessage | null;
    try {
      message = decodeMessage(new Uint8Array(data));
    } catch {
      return;
    }
    if (message) this.#onService(attempt, message);
  }

  // A clipboard, file or chat message, from whichever channel it came on.
  // Returns false for a message of another kind.
  #onService(attempt: Attempt, message: SessionMessage): boolean {
    if (message === "ServiceChannelReady") return true;
    if (message === "ChatAvailable") {
      if (!this.#snapshot.chat.available) this.#update({ chat: { ...this.#snapshot.chat, available: true } });
      return true;
    }
    if (typeof message !== "object") return false;
    if ("Chat" in message) {
      const chat = appendMessage({ ...this.#snapshot.chat, available: true }, false, message.Chat.text, Date.now());
      this.#update({ chat });
    } else if ("FileTransfer" in message) {
      attempt.transfers.receive(message.FileTransfer);
    } else if ("Clipboard" in message || "ClipboardChunk" in message) {
      let content: ClipboardContent | null;
      try {
        content = attempt.clipboard.receive(message);
      } catch {
        // A copy that arrived broken; the next one starts over.
        return true;
      }
      if (content) this.#deviceCopied(content);
    } else {
      return false;
    }
    return true;
  }

  // Sends a clipboard, file or chat message on its channel, or the control
  // channel until that is open.
  #sendService(attempt: Attempt, label: ServiceChannel, message: SessionMessage): boolean {
    const channel = attempt.services[label];
    if (!attempt.finished && channel?.readyState === "open") {
      channel.send(encodeMessage(message));
      return true;
    }
    return this.#send(attempt, message);
  }

  #onControl(attempt: Attempt, data: unknown) {
    const receivedUs = nowUs();
    if (attempt.finished || !(data instanceof ArrayBuffer)) return;
    let message: SessionMessage | null;
    try {
      message = decodeMessage(new Uint8Array(data));
    } catch {
      // Not a message: the native viewer drops it too.
      return;
    }
    if (!message || this.#onService(attempt, message) || typeof message !== "object") return;
    if ("DisplayConfiguration" in message) this.#configure(attempt, message.DisplayConfiguration);
    else if ("ClockSync" in message) {
      if ("Reply" in message.ClockSync) attempt.latency.clockReply(message.ClockSync.Reply, receivedUs);
    } else if ("DisplayCatalog" in message) this.#update({ displays: message.DisplayCatalog.displays });
    else if ("CursorShape" in message) this.#update({ cursor: message.CursorShape.shape });
    else if ("DeviceState" in message) this.#update({ platform: message.DeviceState.platform, safeMode: message.DeviceState.safe_mode });
    else if ("Typing" in message) this.#update({ typing: message.Typing.active });
    else if ("AgentPointerDisplay" in message) this.#update({ agentPointerDisplay: message.AgentPointerDisplay.display_id });
    else if ("CredentialState" in message) this.#update({ credentials: message.CredentialState });
    else if ("MaintenanceState" in message) {
      this.#update({ maintenance: { available: true, inputBlocked: message.MaintenanceState.agent_input_blocked, blackedOut: message.MaintenanceState.blacked_out } });
    } else if ("MaintenanceError" in message) {
      const status = this.#snapshot.status;
      this.#update({
        status: status.state === "restarting" ? { state: "streaming" } : status,
        notice: problemNotice(asSentence(message.MaintenanceError.reason)),
      });
    } else if ("Switching" in message) {
      attempt.drawnAtSwitch = attempt.presenter.stats.drawn;
      this.#update({ switching: message.Switching.reason });
    } else if ("DesktopApproval" in message) {
      const { asking, refusal } = desktopApproval(message.DesktopApproval, Date.now());
      // A new question replaces the last answer, or whatever else was said.
      this.#update({ asking, ...((asking ?? refusal) !== null && { notice: refusal === null ? null : problemNotice(refusal) }) });
    }
  }

  // The device's displays and the stream it starts. The first in each
  // attempt is the Agent's starting profile: the viewer answers with its
  // settings and capabilities, and the Agent settles the stream with the
  // next. Each stream after that starts from a keyframe, whose request
  // also tells the Agent the viewer is ready for it.
  #configure(attempt: Attempt, configuration: Extract<SessionMessage, { DisplayConfiguration: unknown }>["DisplayConfiguration"]) {
    attempt.configurations += 1;
    const { displays, active_display_id: activeDisplayId, stream_id: streamId, format } = configuration;
    attempt.streams.set(streamId, format);
    // A new stream is the new session's video, whichever of it and the
    // Agent's word that the switch is over comes first.
    if (this.#snapshot.switching !== null) this.#update({ switching: null });
    // Annotations can't be drawn on the background desktop.
    const active = displays.find((display) => display.id === activeDisplayId);
    const annotating = this.#snapshot.annotating && active?.session !== "Background";
    this.#update({ displays, activeDisplayId, format, annotating });
    if (!active) return;
    if (!attempt.capabilitiesSent) {
      attempt.capabilitiesSent = true;
      this.#sendSettings(attempt);
      return;
    }
    if (attempt.keyframes.request(streamId, nowUs())) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
    // Wait for the device to confirm the requested monitor. Stream resets
    // and rejected switches must not become a new default.
    if (attempt.pendingMonitor === activeDisplayId && active.session === "Console") {
      this.#videoChoice.monitor = activeDisplayId;
      saveVideoChoice(this.#videoKey, this.#videoChoice);
    }
    attempt.pendingMonitor = null;
    const remembered = this.#rememberedDisplay ?? (active.session === "Console" && !attempt.bootstrap.start_in_background
      ? consoleMonitor(displays, this.#videoChoice.monitor) : null);
    if (attempt.configurations === 2 && remembered !== null && remembered !== activeDisplayId && displays.some((display) => display.id === remembered)) {
      this.#send(attempt, { SelectDisplay: { display_id: remembered } });
    } else {
      this.#rememberedDisplay = activeDisplayId;
    }
    // Each new stream plays until told to pause again.
    if (attempt.paused) this.#send(attempt, { SetVideoPaused: { paused: true } });
  }

  #sendSettings(attempt: Attempt) {
    const { settings, platform, profiles, audio, audioFormats } = this.#snapshot;
    const policy = attempt.bootstrap;
    const messages: SessionMessage[] = [
      { SetPreventIdleLock: { enabled: effective(policy.idle_policy, settings.preventIdleLock) } },
      // What acts on the device, only when the session may.
      ...(policy.grant.control
        ? [
            { SetSessionCloseAction: { action: settings.closeAction } },
            { SetClearClipboardOnClose: { enabled: effective(policy.clear_clipboard_policy, settings.clearClipboard) } },
            { SetWallpaperHidden: { hidden: settings.wallpaperHidden } },
          ]
        : []),
      // Linux display servers can't draw the border.
      ...(platform === "linux" ? [] : [{ SetDisplayBorder: { enabled: settings.displayBorder ?? policy.display_border } }]),
      { SetRecording: { enabled: this.#recorder.active } },
      { SetCursorCapture: { enabled: settings.remoteCursor } },
      // Before the capabilities, so the Agent never starts audio for a
      // page that isn't playing it.
      { SetAudio: { enabled: audio, formats: audioFormats } },
      {
        ViewerCapabilities: {
          profiles: profiles.length ? profiles : [{ codec: "H264", chroma: "Yuv420" }],
          quality: settings.quality,
          chroma: supportsChroma(profiles, settings.chroma) ? settings.chroma : "Yuv420",
          headless_resolution: settings.headless,
        },
      },
    ];
    for (const message of messages) this.#send(attempt, message);
  }

  #onVideo(attempt: Attempt, data: unknown) {
    if (attempt.finished || !(data instanceof ArrayBuffer)) return;
    let packet;
    try {
      packet = parseVideoPacket(new Uint8Array(data));
    } catch {
      attempt.receiver.assembler.stats.invalidPackets += 1;
      return;
    }
    const received = attempt.receiver.receive(packet, nowUs());
    this.#decode(attempt, received.frames, received.requestKeyframe);
  }

  // Gives up frames whose wait is over, and asks again for a keyframe that
  // hasn't come.
  #pollVideo(attempt: Attempt) {
    const now = nowUs();
    const received = attempt.receiver.poll(now);
    this.#decode(attempt, received.frames, received.requestKeyframe);
    // Video came back without word from the Agent.
    if (this.#snapshot.switching !== null && attempt.presenter.stats.drawn > attempt.drawnAtSwitch) this.#update({ switching: null });
    const streamId = attempt.keyframes.poll(now);
    if (streamId !== null) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
  }

  #decode(attempt: Attempt, frames: EncodedFrame[], requestKeyframe: boolean) {
    for (const frame of frames) {
      if (attempt.finished) return;
      const format = attempt.streams.get(frame.streamId);
      if (!format) continue;
      attempt.stats.framesReceived += 1;
      if (frame.keyframe) attempt.keyframes.keyframeArrived(frame.streamId);
      attempt.presenter.decode(frame, format);
      this.#recorder.frame(frame, format, attempt.number);
    }
    if (requestKeyframe) this.#requestKeyframe(attempt);
  }

  #requestKeyframe(attempt: Attempt) {
    const streamId = attempt.receiver.streamId;
    if (streamId !== null && attempt.keyframes.request(streamId, nowUs())) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
  }

  #presented(attempt: Attempt, width: number, height: number) {
    if (attempt.finished) return;
    this.#update({ videoSize: { width, height } });
    if (attempt.presentedAt !== null) return;
    attempt.presentedAt = performance.now();
    this.#everPresented = true;
    this.#failingSince = null;
    this.#update({ status: { state: "streaming" } });
    this.#onVisibility();
  }

  // A hidden page pauses the video, as a minimised native viewer does,
  // unless it is recording; the Agent starts a new stream when it shows
  // again. Showing again also reads the clipboard, where the browser allows.
  readonly #onVisibility = () => {
    const visible = document.visibilityState !== "hidden";
    if (visible) void this.#readClipboard();
    const attempt = this.#attempt;
    if (!attempt || attempt.finished || attempt.presentedAt === null) return;
    const paused = !visible && !this.#recorder.active;
    if (paused === attempt.paused) return;
    attempt.paused = paused;
    if (paused) attempt.keyframes.reset();
    this.#send(attempt, { SetVideoPaused: { paused } });
  };

  readonly #onFocus = () => {
    void this.#readClipboard();
    this.#writePendingClipboard();
  };

  // A click or key press on the screen: a copy from the device that the
  // browser wouldn't take without one goes to the clipboard now.
  #onGesture() {
    this.#writePendingClipboard();
  }

  // The device copied something: it goes on this computer's clipboard.
  #deviceCopied(content: ClipboardContent) {
    if (!this.#takesClipboard()) return;
    const problem = leftOutProblem(content);
    if (problem) this.#update({ notice: problemNotice(`The device’s copy didn’t all arrive: ${problem}.`) });
    if (!hasFormats(content)) return;
    this.#clipboardKnown = content;
    this.#clipboardPending = content;
    this.#writePendingClipboard();
  }

  #writePendingClipboard() {
    const content = this.#clipboardPending;
    if (!content) return;
    void writeComputerClipboard(content).then(
      () => {
        if (this.#clipboardPending === content) this.#clipboardPending = null;
        if (this.#snapshot.clipboardWaiting) this.#update({ clipboardWaiting: false });
      },
      (error: unknown) => {
        if (this.#clipboardPending !== content) return;
        if (error instanceof DOMException && error.name === "NotAllowedError") {
          // Waits for a click or key press on the screen.
          if (!this.#snapshot.clipboardWaiting) this.#update({ clipboardWaiting: true });
        } else {
          this.#clipboardPending = null;
          this.#update({ clipboardWaiting: false, notice: problemNotice(`The device’s copy couldn’t be put on this computer’s clipboard: ${messageOf(error, "the browser refused")}.`) });
        }
      },
    );
  }

  // Reads this computer's clipboard where the browser lets the site read it
  // without asking, and sends what changed.
  //
  // A copy from the device that isn't on this computer's clipboard yet, or
  // that comes during the read, is newer than what was read: sending that
  // would put it over the device's copy and lose it on both.
  async #readClipboard() {
    const attempt = this.#attempt;
    if (!attempt || attempt.finished || !this.#sendsClipboard() || !document.hasFocus() || this.#clipboardPending) return;
    const known = this.#clipboardKnown;
    if (!(await clipboardReadGranted())) return;
    let content: ClipboardContent | null;
    try {
      content = await readComputerClipboard();
    } catch {
      return;
    }
    if (content && this.#attempt === attempt && this.#clipboardKnown === known) await this.#sendClipboard(attempt, content);
  }

  // Sends a copy to the device, unless it has it, and waits until it is
  // on its way.
  async #sendClipboard(attempt: Attempt, content: ClipboardContent) {
    if (sameContent(content, this.#clipboardKnown)) return;
    let messages: SessionMessage[];
    try {
      messages = clipboardMessages(content);
    } catch {
      return;
    }
    const problem = leftOutProblem(content);
    if (problem) this.#update({ notice: problemNotice(`Your copy didn’t all reach the device: ${problem}.`) });
    for (const message of messages) if (!this.#sendService(attempt, CLIPBOARD_CHANNEL, message)) return;
    this.#clipboardKnown = content;
    this.#clipboardPending = null;
    const channel = attempt.services[CLIPBOARD_CHANNEL] ?? attempt.control;
    const deadline = performance.now() + PASTE_DRAIN_MS;
    while (channel && channel.readyState === "open" && channel.bufferedAmount > 0 && performance.now() < deadline) {
      await new Promise((resolve) => window.setTimeout(resolve, 10));
    }
    await new Promise((resolve) => window.setTimeout(resolve, PASTE_SETTLE_MS));
  }

  // What the technician pasted on the screen: a copy goes on the device's
  // clipboard, for its paste keys, and files are pasted there by the Agent.
  async #paste(data: DataTransfer, displayId: DisplayId): Promise<boolean> {
    const attempt = this.#attempt;
    if (!attempt) return false;
    const pasted = await readPaste(data);
    if (pasted.files.length) {
      this.#queueFiles({ files: pasted.files.map((file) => ({ file, relative: file.name })), folders: [] }, { ClipboardPaste: { display_id: displayId } });
      return false;
    }
    if (pasted.content && this.#attempt === attempt) await this.#sendClipboard(attempt, pasted.content);
    return true;
  }

  // Files dropped on the screen go to the window under the drop.
  #drop(data: DataTransfer, displayId: DisplayId, x: number, y: number) {
    void fromDrop(data).then(
      (picked) => {
        if (picked.files.length || picked.folders.length) this.#queueFiles(picked, { Drop: { display_id: displayId, x, y } });
      },
      (error: unknown) => this.#update({ notice: problemNotice(`The dropped files can’t be read: ${messageOf(error, "the browser refused")}.`) }),
    );
  }

  // Sends a message on the attempt's control channel: false when there is
  // none open.
  #send(attempt: Attempt, message: SessionMessage): boolean {
    const control = attempt.control;
    if (attempt.finished || !control || control.readyState !== "open") return false;
    control.send(encodeMessage(message));
    return true;
  }

  // Sends one of the technician's commands, which counts as activity.
  #control(message: SessionMessage): boolean {
    this.#idle?.noteActivity(Date.now());
    const attempt = this.#attempt;
    return attempt ? this.#send(attempt, message) : false;
  }

  #input(input: RemoteInput, automatic: boolean) {
    const attempt = this.#attempt;
    if (!attempt) return;
    if (!automatic) this.#idle?.noteActivity(Date.now());
    // Input stays in order: a press or turn of the wheel with a position
    // takes the place of a move waiting to go, anything else follows it.
    if ("PointerButtonAt" in input || "WheelAt" in input) attempt.pendingMove = null;
    else this.#flushMove(attempt);
    if (this.#send(attempt, { Input: input })) attempt.keysDown.note(input);
  }

  #move(displayId: DisplayId, x: number, y: number) {
    const attempt = this.#attempt;
    if (!attempt) return;
    this.#idle?.noteActivity(Date.now());
    attempt.pendingMove = { displayId, x, y };
    if ((attempt.control?.bufferedAmount ?? 0) <= MOVE_BUFFER_BYTES) this.#flushMove(attempt);
  }

  #flushMove(attempt: Attempt) {
    const move = attempt.pendingMove;
    if (!move) return;
    attempt.pendingMove = null;
    this.#send(attempt, { Input: { PointerMove: { display_id: move.displayId, x: move.x, y: move.y } } });
  }
}
