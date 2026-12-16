// A remote session in the browser: the website's counterpart of the native
// viewer (remote/src/transport). The page opens a session through a
// handoff; then each attempt signals over the server's WebSocket, answers
// the Agent's WebRTC offer, and takes the control and video channels the
// Agent opens. A failed attempt resumes the session and tries again, as
// the native viewer does, until the session can't go on.
//
// The page reads `snapshot` through `subscribe`, and gives the session the
// canvas to draw on and take input from.
import { apiFetch, expectJson } from "../../lib/http";
import { viewerCertificate } from "./identity.ts";
import {
  Backoff,
  type ConnectionPath,
  type Failure,
  IdleDisconnect,
  type OutgoingSignal,
  RECONNECT_TITLES,
  type ReconnectReason,
  SESSION_ENDED_CLOSE_CODES,
  STABLE_CONNECTION_MS,
  SUPERSEDED_CLOSE_CODE,
  type SessionBootstrap,
  type Signal,
  candidateInit,
  candidateSignal,
  connectionPath,
  disposition,
  effective,
  failureText,
  parseBootstrap,
  parseSignal,
  reconnectReason,
  resumeFailureReason,
  signalProtocols,
  signalSocketUrl,
  typedTextProblem,
} from "./model.ts";
import { VideoPresenter } from "./presenter.ts";
import {
  CONTROL_CHANNEL,
  type CursorShape,
  type DevicePlatform,
  type Display,
  type DisplayId,
  type QualityPreset,
  type RemoteInput,
  type SessionCloseAction,
  type SessionMessage,
  VIDEO_CHANNEL,
  decodeMessage,
  encodeMessage,
} from "./protocol.ts";
import { type EncodedFrame, KeyframeRequests, VideoReceiver, parseVideoPacket } from "./video.ts";
import { attachInput } from "./viewer-input.ts";

// How often the viewer tells the server the session is in use, and asks
// the Agent for its offer until the connection is up.
const ACTIVITY_INTERVAL_MS = 30_000;
const READY_INTERVAL_MS = 2_000;
// How long WebRTC may stay disconnected, and the video take to start,
// before the attempt fails.
const DISCONNECTED_GRACE_MS = 10_000;
const VIDEO_TIMEOUT_MS = 30_000;
// The most ICE candidates kept until the offer arrives.
const MAX_PENDING_CANDIDATES = 256;
// Pointer moves wait while more than this is waiting to be sent.
const MOVE_BUFFER_BYTES = 16 * 1024;

export type SessionStatus =
  | { state: "starting" }
  | { state: "approval"; remainingSeconds: number; receivedAt: number }
  | { state: "connecting" }
  | { state: "streaming" }
  | { state: "reconnecting"; title: string; since: number; retryAt: number | null }
  // `code` is the server's, when it refused to start the session.
  | { state: "ended"; message: string; byUser: boolean; code?: string };

// The technician's choices for the session, kept across reconnects. A null
// choice follows the company's policy.
export type SessionSettings = {
  quality: QualityPreset;
  preventIdleLock: boolean | null;
  clearClipboard: boolean | null;
  displayBorder: boolean | null;
  closeAction: SessionCloseAction;
  wallpaperHidden: boolean;
  remoteCursor: boolean;
};

export type SessionSnapshot = {
  status: SessionStatus;
  bootstrap: SessionBootstrap | null;
  platform: DevicePlatform | null;
  safeMode: boolean;
  displays: Display[];
  activeDisplayId: DisplayId | null;
  videoSize: { width: number; height: number } | null;
  cursor: CursorShape;
  path: ConnectionPath | null;
  // The device is typing text it was sent.
  typing: boolean;
  settings: SessionSettings;
  idleMinutes: number | null;
  notice: string | null;
};

type Attempt = {
  bootstrap: SessionBootstrap;
  pc: RTCPeerConnection;
  ws: WebSocket | null;
  control: RTCDataChannel | null;
  receiver: VideoReceiver;
  keyframes: KeyframeRequests;
  presenter: VideoPresenter;
  pendingCandidates: RTCIceCandidateInit[];
  remoteDescriptionSet: boolean;
  offerReceived: boolean;
  // WebRTC connected at some point in the attempt.
  connected: boolean;
  disconnectedSince: number | null;
  // When the wait for video began; the device's user answering a prompt
  // doesn't count.
  waitingSince: number;
  approvalSince: number | null;
  configurations: number;
  capabilitiesSent: boolean;
  presentedAt: number | null;
  paused: boolean;
  pendingMove: { displayId: DisplayId; x: number; y: number } | null;
  timers: number[];
  signalRetry: number | null;
  signalBackoff: Backoff;
  statsDue: number;
  finished: boolean;
  finish: (failure: Failure | null) => void;
};

const nowUs = () => performance.now() * 1_000;

// The server's error text, a sentence fragment, from a failed response.
async function responseError(response: Response): Promise<string> {
  try {
    const body: unknown = await response.json();
    if (body && typeof body === "object" && "error" in body && typeof body.error === "string") return body.error;
  } catch {
    // No JSON.
  }
  return "";
}

// Redeems a handoff the website made, with this browser as the viewer. A
// refusal throws the server's RequestError, with its code.
export async function redeemHandoff(handoffToken: string): Promise<SessionBootstrap> {
  const response = await apiFetch("/v1/remote/handoffs/redeem", { method: "POST", headers: { Authorization: `Bearer ${handoffToken}` } });
  return parseBootstrap(await expectJson<unknown>(response, "The remote session couldn’t be started."));
}

const sessionPath = (bootstrap: SessionBootstrap, action: string) => `/v1/remote/sessions/${encodeURIComponent(bootstrap.session_id)}/${action}`;
const bearer = (bootstrap: SessionBootstrap) => ({ Authorization: `Bearer ${bootstrap.signaling_token}` });

// What resuming the session found: the bootstrap to go on with, the end
// of the session, or, when it couldn't resume, what that says about why.
type Resumed = { bootstrap: SessionBootstrap } | { ended: Failure } | { reason: ReconnectReason | null };

async function resume(bootstrap: SessionBootstrap): Promise<Resumed> {
  let response: Response;
  try {
    response = await apiFetch(sessionPath(bootstrap, "resume"), { method: "POST", headers: bearer(bootstrap) });
  } catch {
    return { reason: resumeFailureReason(null) };
  }
  if (response.ok) {
    try {
      return { bootstrap: parseBootstrap(await response.json()) };
    } catch {
      return { reason: null };
    }
  }
  if ([400, 401, 403, 404, 410].includes(response.status)) {
    return { ended: { kind: "ended", reason: response.status === 410 ? "" : await responseError(response) } };
  }
  await response.body?.cancel();
  return { reason: resumeFailureReason(response.status) };
}

// Ends the session on the server, also while the page unloads.
function endOnServer(bootstrap: SessionBootstrap) {
  void apiFetch(sessionPath(bootstrap, "end"), { method: "POST", keepalive: true, headers: bearer(bootstrap) }).catch(() => undefined);
}

export type SessionOptions = {
  // Starts the session: makes a handoff and redeems it.
  open: () => Promise<SessionBootstrap>;
};

export class RemoteSession {
  readonly #open: () => Promise<SessionBootstrap>;
  readonly #listeners = new Set<() => void>();
  #snapshot: SessionSnapshot = {
    status: { state: "starting" },
    bootstrap: null,
    platform: null,
    safeMode: false,
    displays: [],
    activeDisplayId: null,
    videoSize: null,
    cursor: "Default",
    path: null,
    typing: false,
    settings: {
      quality: "Balanced",
      preventIdleLock: null,
      clearClipboard: null,
      displayBorder: null,
      closeAction: "no_action",
      wallpaperHidden: false,
      remoteCursor: true,
    },
    idleMinutes: null,
    notice: null,
  };
  #started = false;
  #ended = false;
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

  constructor(options: SessionOptions) {
    this.#open = options.open;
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

  start() {
    if (this.#started) return;
    this.#started = true;
    document.addEventListener("visibilitychange", this.#onVisibility);
    void this.#run();
  }

  // The canvas the video is drawn on and input comes from.
  attachCanvas(canvas: HTMLCanvasElement | null) {
    if (canvas === this.#canvas) return;
    this.#detachInput?.();
    this.#detachInput = null;
    this.#canvas = canvas;
    this.#attempt?.presenter.attach(canvas);
    if (!canvas) return;
    this.#detachInput = attachInput(canvas, {
      displayId: () => (this.#attempt?.presentedAt != null ? this.#snapshot.activeDisplayId : null),
      videoSize: () => this.#snapshot.videoSize,
      send: (input, automatic) => this.#input(input, automatic),
      move: (displayId, x, y) => this.#move(displayId, x, y),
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
    this.#update({ status: { state: "ended", message: "You ended the session.", byUser: true } });
    this.#dispose();
  }

  // Skips the wait before the next reconnect.
  retryNow() {
    this.#wake?.();
  }

  selectDisplay(displayId: DisplayId) {
    this.#control({ SelectDisplay: { display_id: displayId } });
  }

  setQuality(quality: QualityPreset) {
    this.#updateSettings({ quality });
    this.#control({ SetQuality: { preset: quality } });
  }

  sendSecureAttention() {
    this.#control("SendSecureAttention");
  }

  // Has the device type `text`, as if on its keyboard.
  typeText(text: string): boolean {
    const problem = typedTextProblem(text);
    const displayId = this.#snapshot.activeDisplayId;
    if (problem || displayId === null) {
      this.#update({ notice: problem ?? "The device’s display isn’t showing yet." });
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

  #update(change: Partial<SessionSnapshot>) {
    this.#snapshot = { ...this.#snapshot, ...change };
    for (const listener of this.#listeners) listener();
  }

  #updateSettings(change: Partial<SessionSettings>) {
    this.#update({ settings: { ...this.#snapshot.settings, ...change } });
  }

  #dispose() {
    document.removeEventListener("visibilitychange", this.#onVisibility);
    if (this.#idleTimer !== null) window.clearInterval(this.#idleTimer);
    this.#idleTimer = null;
    this.#detachInput?.();
    this.#detachInput = null;
  }

  // Stops for good after `failure`, telling the server, unless the session
  // is another socket's now.
  #stop(failure: Failure) {
    if (this.#ended) return;
    this.#ended = true;
    if (this.#bootstrap && failure.kind !== "superseded") endOnServer(this.#bootstrap);
    this.#close(null);
    this.#update({ status: { state: "ended", message: failureText(failure), byUser: false } });
    this.#dispose();
  }

  async #run() {
    let bootstrap: SessionBootstrap;
    try {
      const [opened, certificate] = await Promise.all([this.#open(), viewerCertificate()]);
      bootstrap = opened;
      this.#certificate = certificate;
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
    this.#update({ bootstrap, idleMinutes: idle.minutes, status: { state: "connecting" } });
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
      let reconnecting = { state: "reconnecting", title: RECONNECT_TITLES[reconnectReason(failure)], since: this.#failingSince } as const;
      this.#update({ status: { ...reconnecting, retryAt: null }, path: null });
      // Resuming gives both ends new relay credentials and has the Agent
      // start its side again; the wait gives it time to.
      const resumed = await resume(bootstrap);
      if (this.#ended) return;
      if ("ended" in resumed) {
        this.#stop(resumed.ended);
        return;
      }
      if ("bootstrap" in resumed) {
        bootstrap = resumed.bootstrap;
        this.#bootstrap = resumed.bootstrap;
      } else if (resumed.reason) {
        reconnecting = { ...reconnecting, title: RECONNECT_TITLES[resumed.reason] };
      }
      this.#update({ status: { ...reconnecting, retryAt: Date.now() + delay } });
      await this.#sleep(delay);
      if (!this.#ended) this.#update({ status: { ...reconnecting, retryAt: null } });
    }
  }

  #sleep(ms: number) {
    return new Promise<void>((resolve) => {
      const done = () => {
        window.clearTimeout(timer);
        this.#wake = null;
        resolve();
      };
      const timer = window.setTimeout(done, ms);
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
    return new Promise((resolve) => {
      const attempt: Attempt = {
        bootstrap,
        pc,
        ws: null,
        control: null,
        receiver: new VideoReceiver(),
        keyframes: new KeyframeRequests(),
        presenter: new VideoPresenter({
          onSize: (width, height) => this.#presented(attempt, width, height),
          onNeedKeyframe: () => {
            attempt.receiver.markLoss();
            this.#requestKeyframe(attempt);
          },
          onUnsupported: (message) => this.#fail(attempt, { kind: "unsupported", message }),
          onFailed: (message) => this.#fail(attempt, { kind: "video_failed", message }),
        }),
        pendingCandidates: [],
        remoteDescriptionSet: false,
        offerReceived: false,
        connected: false,
        disconnectedSince: null,
        waitingSince: performance.now(),
        approvalSince: null,
        configurations: 0,
        capabilitiesSent: false,
        presentedAt: null,
        paused: false,
        pendingMove: null,
        timers: [],
        signalRetry: null,
        signalBackoff: new Backoff(),
        statsDue: 0,
        finished: false,
        finish: resolve,
      };
      this.#attempt = attempt;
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
    attempt.pc.close();
    attempt.presenter.close();
    attempt.control = null;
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
        this.#update({ status: { state: "approval", remainingSeconds: signal.remaining_seconds, receivedAt: Date.now() } });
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
    if (attempt.disconnectedSince !== null && now - attempt.disconnectedSince >= DISCONNECTED_GRACE_MS) {
      this.#fail(attempt, { kind: "peer_failed", connected: attempt.connected });
      return;
    }
    if (attempt.presentedAt === null && attempt.approvalSince === null && now - attempt.waitingSince >= VIDEO_TIMEOUT_MS) {
      this.#fail(attempt, { kind: "no_video", offerReceived: attempt.offerReceived, connected: attempt.connected });
      return;
    }
    if (attempt.connected && now >= attempt.statsDue) {
      attempt.statsDue = now + 2_000;
      void attempt.pc.getStats().then(
        (report) => {
          if (this.#attempt !== attempt || attempt.finished) return;
          const path = connectionPath(report.values() as Iterable<Record<string, unknown>>);
          if (path !== this.#snapshot.path) this.#update({ path });
        },
        () => undefined,
      );
    }
  }

  #channel(attempt: Attempt, channel: RTCDataChannel) {
    if (attempt.finished) return;
    if (channel.label === CONTROL_CHANNEL) {
      attempt.control = channel;
      channel.binaryType = "arraybuffer";
      channel.bufferedAmountLowThreshold = MOVE_BUFFER_BYTES;
      channel.onmessage = (event) => this.#onControl(attempt, event.data);
      channel.onbufferedamountlow = () => this.#flushMove(attempt);
      channel.onclose = () => this.#fail(attempt, { kind: "control_closed" });
    } else if (channel.label === VIDEO_CHANNEL) {
      channel.binaryType = "arraybuffer";
      channel.onmessage = (event) => this.#onVideo(attempt, event.data);
    }
    // Audio, chat, the clipboard and files aren't in the browser viewer.
  }

  #onControl(attempt: Attempt, data: unknown) {
    if (attempt.finished || !(data instanceof ArrayBuffer)) return;
    let message: SessionMessage | null;
    try {
      message = decodeMessage(new Uint8Array(data));
    } catch {
      // Not a message: the native viewer drops it too.
      return;
    }
    if (!message || typeof message !== "object") return;
    if ("DisplayConfiguration" in message) this.#configure(attempt, message.DisplayConfiguration);
    else if ("DisplayCatalog" in message) this.#update({ displays: message.DisplayCatalog.displays });
    else if ("CursorShape" in message) this.#update({ cursor: message.CursorShape.shape });
    else if ("DeviceState" in message) this.#update({ platform: message.DeviceState.platform, safeMode: message.DeviceState.safe_mode });
    else if ("Typing" in message) this.#update({ typing: message.Typing.active });
  }

  // The device's displays and the stream it starts. The first in each
  // attempt is the Agent's starting profile: the viewer answers with its
  // settings and capabilities, and the Agent settles the stream with the
  // next. Each stream after that starts from a keyframe, whose request
  // also tells the Agent the viewer is ready for it.
  #configure(attempt: Attempt, configuration: Extract<SessionMessage, { DisplayConfiguration: unknown }>["DisplayConfiguration"]) {
    attempt.configurations += 1;
    const { displays, active_display_id: activeDisplayId, stream_id: streamId } = configuration;
    this.#update({ displays, activeDisplayId });
    if (!displays.some((display) => display.id === activeDisplayId)) return;
    if (!attempt.capabilitiesSent) {
      attempt.capabilitiesSent = true;
      this.#sendSettings(attempt);
      return;
    }
    if (attempt.keyframes.request(streamId, nowUs())) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
    const remembered = this.#rememberedDisplay;
    if (attempt.configurations === 2 && remembered !== null && remembered !== activeDisplayId && displays.some((display) => display.id === remembered)) {
      this.#send(attempt, { SelectDisplay: { display_id: remembered } });
    } else {
      this.#rememberedDisplay = activeDisplayId;
    }
    // Each new stream plays until told to pause again.
    if (attempt.paused) this.#send(attempt, { SetVideoPaused: { paused: true } });
  }

  #sendSettings(attempt: Attempt) {
    const { settings, platform } = this.#snapshot;
    const policy = attempt.bootstrap;
    const messages: SessionMessage[] = [
      { SetPreventIdleLock: { enabled: effective(policy.idle_policy, settings.preventIdleLock) } },
      { SetSessionCloseAction: { action: settings.closeAction } },
      { SetClearClipboardOnClose: { enabled: effective(policy.clear_clipboard_policy, settings.clearClipboard) } },
      // Linux display servers can't draw the border.
      ...(platform === "linux" ? [] : [{ SetDisplayBorder: { enabled: settings.displayBorder ?? policy.display_border } }]),
      { SetWallpaperHidden: { hidden: settings.wallpaperHidden } },
      { SetRecording: { enabled: false } },
      { SetCursorCapture: { enabled: settings.remoteCursor } },
      // Before the capabilities, so the Agent never starts audio.
      { SetAudio: { enabled: false, formats: [] } },
      {
        ViewerCapabilities: {
          profiles: [{ codec: "H264", chroma: "Yuv420" }],
          quality: settings.quality,
          chroma: "Yuv420",
          headless_resolution: { width: 1280, height: 720 },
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
    const streamId = attempt.keyframes.poll(now);
    if (streamId !== null) this.#send(attempt, { RequestKeyframe: { stream_id: streamId } });
  }

  #decode(attempt: Attempt, frames: EncodedFrame[], requestKeyframe: boolean) {
    for (const frame of frames) {
      if (attempt.finished) return;
      if (frame.keyframe) attempt.keyframes.keyframeArrived(frame.streamId);
      attempt.presenter.decode(frame);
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

  // A hidden page pauses the video, as a minimised native viewer does; the
  // Agent starts a new stream when it shows again.
  readonly #onVisibility = () => {
    const attempt = this.#attempt;
    if (!attempt || attempt.finished || attempt.presentedAt === null) return;
    const hidden = document.visibilityState === "hidden";
    if (hidden === attempt.paused) return;
    attempt.paused = hidden;
    if (hidden) attempt.keyframes.reset();
    this.#send(attempt, { SetVideoPaused: { paused: hidden } });
  };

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
    this.#send(attempt, { Input: input });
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
