// What the browser viewer's page and connection share, without the browser
// APIs: addresses, the server's session and signaling messages, when to
// reconnect, and what to tell the technician. Imports carry the .ts
// extension so node:test can load this module directly.
import type { CursorShape, DesktopApproval, DesktopSession, Display, QualityPreset } from "./protocol.ts";
import { ALL_DISPLAYS_ID } from "./protocol.ts";

const socketUrl = (location: Pick<Location, "protocol" | "host">, sessionId: string, action: string) =>
  `${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}/v1/remote/sessions/${encodeURIComponent(sessionId)}/${action}`;
export const signalSocketUrl = (location: Pick<Location, "protocol" | "host">, sessionId: string) => socketUrl(location, sessionId, "signal?role=client");
export const resumeSocketUrl = (location: Pick<Location, "protocol" | "host">, sessionId: string) => socketUrl(location, sessionId, "resume");

// A browser can't set a WebSocket's Authorization header, so the session
// token goes as a second subprotocol, which the server never echoes.
export const signalProtocols = (token: string) => ["meshrmm.signal", `meshrmm.token.${token}`];

export type TogglePolicy = { enabled: boolean; allow_override: boolean };
// `minutes` null never disconnects.
export type IdleDisconnectPolicy = { minutes: number | null; allow_override: boolean };

// What the session may do on the device beyond showing it, as the server
// decided from the technician's roles. The Agent has its own copy from the
// server and refuses the rest, so this one only explains that.
export type SessionGrant = {
  control: boolean;
  clipboard_to_device: boolean;
  clipboard_from_device: boolean;
  files_to_device: boolean;
  files_from_device: boolean;
  background: boolean;
};

export const VIEW_ONLY_GRANT: SessionGrant = {
  control: false,
  clipboard_to_device: false,
  clipboard_from_device: false,
  files_to_device: false,
  files_from_device: false,
  background: false,
};

// Why something isn't offered, in the Agent's words
// (crates/protocol-types/src/session_grant.rs).
export const DENIED: Record<keyof SessionGrant, string> = {
  control: "Your role lets you view this device, not control it",
  clipboard_to_device: "Your role doesn’t let you send your clipboard to this device",
  clipboard_from_device: "Your role doesn’t let you copy from this device",
  files_to_device: "Your role doesn’t let you send files to this device",
  files_from_device: "Your role doesn’t let you receive files from this device",
  background: "Your role doesn’t let you use this device’s background desktop",
};

const GRANT_PARTS = Object.keys(DENIED) as (keyof SessionGrant)[];

function sessionGrant(value: unknown): SessionGrant {
  const granted = isRecord(value) ? value : {};
  const grant = { ...VIEW_ONLY_GRANT };
  for (const part of GRANT_PARTS) grant[part] = granted[part] === true;
  return grant;
}

// What to tell the technician when a role change let the session do more or
// less than before, or null when it didn't.
export function grantChangeNotice(before: SessionGrant, after: SessionGrant): string | null {
  if (GRANT_PARTS.every((part) => before[part] === after[part])) return null;
  // Only Windows has a background desktop, and the displays list it.
  const denied = GRANT_PARTS.filter((part) => part !== "background" && !after[part]).map((part) => `${DENIED[part]}.`);
  return ["Your permissions for this device changed.", ...denied].join(" ");
}

// The clipboard setting's label, which says when it works one way only.
export function clipboardSyncLabel(grant: SessionGrant): string {
  if (grant.clipboard_to_device && grant.clipboard_from_device) return "Sync the clipboard";
  if (grant.clipboard_to_device) return "Sync the clipboard (to the device only)";
  if (grant.clipboard_from_device) return "Sync the clipboard (from the device only)";
  return "Sync the clipboard (not allowed by your role)";
}

// What redeeming a handoff or resuming a session gives the viewer.
export type SessionBootstrap = {
  session_id: string;
  signaling_token: string;
  expires_at_unix_ms: number;
  ice_servers: { urls: string[]; username?: string; credential?: string }[];
  start_in_background: boolean;
  idle_policy: TogglePolicy;
  idle_disconnect: IdleDisconnectPolicy;
  clear_clipboard_policy: TogglePolicy;
  display_border: boolean;
  grant: SessionGrant;
};

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);

function togglePolicy(value: unknown): TogglePolicy {
  const policy = isRecord(value) ? value : {};
  return { enabled: policy.enabled !== false, allow_override: policy.allow_override !== false };
}

function idleDisconnectPolicy(value: unknown): IdleDisconnectPolicy {
  const policy = isRecord(value) ? value : {};
  const minutes = typeof policy.minutes === "number" && Number.isInteger(policy.minutes) && policy.minutes > 0 ? policy.minutes : null;
  return { minutes, allow_override: policy.allow_override !== false };
}

// The server's session bootstrap, or an error for anything else.
export function parseBootstrap(value: unknown): SessionBootstrap {
  if (!isRecord(value) || typeof value.session_id !== "string" || typeof value.signaling_token !== "string" || !Array.isArray(value.ice_servers)) {
    throw new Error("The server's answer had no remote session in it.");
  }
  return {
    session_id: value.session_id,
    signaling_token: value.signaling_token,
    expires_at_unix_ms: typeof value.expires_at_unix_ms === "number" ? value.expires_at_unix_ms : 0,
    // RTCPeerConnection refuses a server without addresses, so there are none.
    ice_servers: value.ice_servers
      .filter(isRecord)
      .map((server) => ({
        urls: (Array.isArray(server.urls) ? server.urls : [server.urls]).filter((url): url is string => typeof url === "string" && url !== ""),
        ...(typeof server.username === "string" ? { username: server.username } : {}),
        ...(typeof server.credential === "string" ? { credential: server.credential } : {}),
      }))
      .filter((server) => server.urls.length > 0),
    start_in_background: value.start_in_background === true,
    idle_policy: togglePolicy(value.idle_policy),
    idle_disconnect: idleDisconnectPolicy(value.idle_disconnect),
    clear_clipboard_policy: togglePolicy(value.clear_clipboard_policy),
    display_border: value.display_border !== false,
    grant: sessionGrant(value.grant),
  };
}

// The setting in force: the technician's choice where the company allows
// one, else the company's.
export const effective = (policy: TogglePolicy, choice: boolean | null) => (policy.allow_override && choice !== null ? choice : policy.enabled);

// A message on the session's signaling socket, as the Agent and server send
// them (crates/protocol-types/src/signaling.rs).
export type Signal =
  | { type: "ready" }
  | { type: "offer"; sdp: string }
  | { type: "ice_candidate"; candidate: string; sdp_mid?: string; sdp_mline_index?: number; username_fragment?: string }
  | { type: "ice_complete" }
  | { type: "awaiting_approval"; remaining_seconds: number; refuse_unanswered: boolean }
  | { type: "peer_left" }
  | { type: "error"; message: string; code?: string };

// A signaling message the browser acts on, or null for any other.
export function parseSignal(text: string): Signal | null {
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return null;
  }
  if (!isRecord(value)) return null;
  switch (value.type) {
    case "offer":
      return typeof value.sdp === "string" ? { type: "offer", sdp: value.sdp } : null;
    case "ice_candidate":
      if (typeof value.candidate !== "string") return null;
      return {
        type: "ice_candidate",
        candidate: value.candidate,
        ...(typeof value.sdp_mid === "string" ? { sdp_mid: value.sdp_mid } : {}),
        ...(typeof value.sdp_mline_index === "number" ? { sdp_mline_index: value.sdp_mline_index } : {}),
        ...(typeof value.username_fragment === "string" ? { username_fragment: value.username_fragment } : {}),
      };
    case "ready":
    case "ice_complete":
    case "peer_left":
      return { type: value.type };
    case "awaiting_approval":
      return {
        type: "awaiting_approval",
        remaining_seconds: typeof value.remaining_seconds === "number" ? value.remaining_seconds : 0,
        refuse_unanswered: value.refuse_unanswered === true,
      };
    case "error":
      return {
        type: "error",
        message: typeof value.message === "string" ? value.message : "",
        ...(typeof value.code === "string" ? { code: value.code } : {}),
      };
    default:
      return null;
  }
}

// What the browser sends on the signaling socket.
export type OutgoingSignal =
  | { type: "ready" }
  | { type: "activity" }
  | { type: "end_session" }
  | { type: "answer"; sdp: string }
  | { type: "ice_candidate"; candidate: string; sdp_mid?: string; sdp_mline_index?: number; username_fragment?: string }
  | { type: "ice_complete" };

// The browser's ICE candidate as a signal, leaving out what it doesn't
// know.
export function candidateSignal(candidate: { candidate: string; sdpMid?: string | null; sdpMLineIndex?: number | null; usernameFragment?: string | null }): OutgoingSignal {
  return {
    type: "ice_candidate",
    candidate: candidate.candidate,
    ...(candidate.sdpMid != null ? { sdp_mid: candidate.sdpMid } : {}),
    ...(candidate.sdpMLineIndex != null ? { sdp_mline_index: candidate.sdpMLineIndex } : {}),
    ...(candidate.usernameFragment != null ? { username_fragment: candidate.usernameFragment } : {}),
  };
}

// The Agent's candidate for RTCPeerConnection.addIceCandidate, which needs
// a media section: without one named, the session's only one, its data
// channels'.
export const candidateInit = (signal: Extract<Signal, { type: "ice_candidate" }>) => ({
  candidate: signal.candidate,
  sdpMid: signal.sdp_mid ?? null,
  sdpMLineIndex: signal.sdp_mline_index ?? (signal.sdp_mid === undefined ? 0 : null),
  usernameFragment: signal.username_fragment ?? null,
});

// The server closes the viewer's signaling socket with 4001 (or 1008)
// when the session has ended, and with 4000 when another socket took its
// place.
export const SESSION_ENDED_CLOSE_CODES: readonly number[] = [4001, 1008];
export const SUPERSEDED_CLOSE_CODE = 4000;

// What the server says of a session that ended when it no longer knows why.
const ENDED_WITHOUT_REASON = "the remote session has ended";

// Why an attempt to connect failed.
export type Failure =
  // The Agent stopped the session, saying why.
  | { kind: "agent"; message: string; code?: string }
  | { kind: "agent_left" }
  // The server ended the session, or no longer has it.
  | { kind: "ended"; reason: string }
  | { kind: "superseded" }
  | { kind: "signaling_lost" }
  | { kind: "peer_failed"; connected: boolean }
  | { kind: "no_video"; offerReceived: boolean; connected: boolean }
  | { kind: "control_closed" }
  // The browser couldn't decode the video, again and again.
  | { kind: "video_failed"; message: string }
  // The browser can't decode the device's video at all.
  | { kind: "unsupported"; message: string }
  | { kind: "idle"; minutes: number };

// Retrying a session that can't start ends at the third failed attempt or
// after a minute, not counting the time the device's user took to accept.
export const STARTUP_ATTEMPTS = 3;
export const STARTUP_DEADLINE_MS = 60_000;

export type Disposition = "retry" | "give_up" | "terminal";

// What follows a failed attempt, as in the native viewer (remote/src/
// reconnect.rs): once the video has shown, the viewer reconnects until the
// session ends; before that, it tries a few times.
export function disposition(failure: Failure, everPresented: boolean, startupFailures: number, startupElapsedMs: number): Disposition {
  switch (failure.kind) {
    case "ended":
    case "superseded":
    case "unsupported":
    case "idle":
      return "terminal";
    case "agent":
      if (failure.code === "identity_mismatch" || failure.code === "connection_declined" || failure.code === "connection_unanswered") return "terminal";
      if (!everPresented && (failure.code === "video_encoder_unavailable" || failure.code === "no_mutual_profile" || failure.code === "screen_recording_denied" || failure.code === "sign_in_required")) return "terminal";
      break;
    default:
      break;
  }
  if (everPresented) return "retry";
  return startupFailures >= STARTUP_ATTEMPTS || startupElapsedMs >= STARTUP_DEADLINE_MS ? "give_up" : "retry";
}

// Why the page is reconnecting, as far as it can tell, which it says as the
// native viewer does (remote/src/reconnect.rs).
export type ReconnectReason = "device_unavailable" | "server_lost" | "interrupted" | "video_restarting";

export const RECONNECT_TITLES: Record<ReconnectReason, string> = {
  device_unavailable: "The device is restarting or offline",
  server_lost: "The connection to the server was lost",
  interrupted: "The connection to the device was interrupted",
  video_restarting: "Restarting the device’s display",
};

export type RestartMode = "normal" | "safe";

export function restartTitle(mode: RestartMode): string {
  return mode === "safe" ? "Restarting in Safe Mode with Networking…" : "Restarting the remote computer…";
}

export function reconnectTitle(reason: ReconnectReason, online: boolean, restart?: RestartMode): string {
  // While the server is unreachable even the device presence may be stale.
  if (reason === "server_lost") return RECONNECT_TITLES.server_lost;
  if (restart) return restartTitle(restart);
  return RECONNECT_TITLES[online ? reason : "device_unavailable"];
}

export function reconnectReason(failure: Failure): ReconnectReason {
  switch (failure.kind) {
    case "agent_left":
      return "device_unavailable";
    case "no_video":
      // An answer without a connection is the network's doing, not the
      // device's.
      return failure.offerReceived && !failure.connected ? "interrupted" : "device_unavailable";
    case "signaling_lost":
      return "server_lost";
    case "peer_failed":
      return "interrupted";
    default:
      return "video_restarting";
  }
}

// What a resume the server refused with `status` says about why: it answers
// 409 for a device that is offline.
export function resumeFailureReason(status: number): ReconnectReason | null {
  return status === 409 || status >= 500 ? "device_unavailable" : null;
}

// A browser relays over TLS on the HTTPS port only when the server serves
// HTTPS itself; behind a proxy it needs UDP (docs/self-hosting.md#turn).
const NETWORK_ADVICE =
  "The browser reaches the device over UDP, directly or through this server’s relay, or through the relay on the HTTPS port when the server serves HTTPS itself, and a firewall may be blocking them. The MeshRMM Remote app can also relay through a proxy such as Cloudflare.";

// Why the session stopped, for the technician.
export function failureText(failure: Failure): string {
  switch (failure.kind) {
    case "agent":
      return signalErrorText(failure.message, failure.code);
    case "agent_left":
      return "The device left the session.";
    case "ended": {
      const reason = failure.reason.trim();
      if (!reason || reason === ENDED_WITHOUT_REASON) return "The session has ended.";
      // Quick Support's reasons are whole sentences.
      return reason.endsWith(".") ? reason : `The session ended: ${reason}.`;
    }
    case "superseded":
      return "The session was opened somewhere else.";
    case "signaling_lost":
      return "The connection to the server was lost.";
    case "peer_failed":
      return failure.connected ? "The connection to the device was lost." : `The browser couldn’t connect to the device. ${NETWORK_ADVICE}`;
    case "no_video":
      if (!failure.offerReceived) return "The device didn’t answer. It may be busy, or its Agent may need an update.";
      if (!failure.connected) return `The browser couldn’t connect to the device. ${NETWORK_ADVICE}`;
      return "The device’s video didn’t start.";
    case "control_closed":
      return "The device closed the session’s controls.";
    case "video_failed":
    case "unsupported":
      return failure.message;
    case "idle":
      return `The session was disconnected after ${idleLabel(failure.minutes)} of inactivity.`;
  }
}

// What to tell the technician about the Agent's error.
export function signalErrorText(message: string, code: string | undefined): string {
  switch (code) {
    case "connection_declined":
      return "The person at the device declined the connection.";
    case "connection_unanswered":
      return "Nobody at the device answered the request to connect, so it was refused.";
    case "no_mutual_profile":
      return "The device can’t send video this browser can show. Use the MeshRMM Remote app instead.";
    case "video_encoder_unavailable":
      return "The device has no video encoder it can use.";
    case "identity_mismatch":
      return "The device refused this browser’s identity.";
    case "capture_unavailable":
      return "The device couldn’t capture its screen.";
    case "sign_in_required":
      return "The device is at its sign-in screen, which its desktop doesn’t let MeshRMM show. Someone has to sign in at the device before you connect.";
    case "screen_recording_denied":
      return "The Mac doesn’t let MeshRMM Agent record its screen. Someone at the Mac has to allow it in System Settings, under Privacy & Security > Screen & System Audio Recording, and choose Quit & Reopen.";
    default: {
      const text = message.trim();
      if (!text) return "The device ended the session.";
      const sentence = text[0].toUpperCase() + text.slice(1);
      return /[.!?…]$/u.test(sentence) ? sentence : `${sentence}.`;
    }
  }
}

// The delay before each reconnect: 1, 2, 4 and 8 seconds, then 15.
export class Backoff {
  #next = 1_000;

  delay() {
    const delay = this.#next;
    this.#next = Math.min(this.#next * 2, 15_000);
    return delay;
  }

  reset() {
    this.#next = 1_000;
  }
}

// An attempt that streamed this long resets the reconnect delay.
export const STABLE_CONNECTION_MS = 20_000;

// The idle times a technician may choose; the company's default is one.
export const IDLE_DISCONNECT_MINUTES: readonly number[] = [5, 10, 15, 30, 60, 120, 240, 480];

export function idleLabel(minutes: number | null): string {
  if (minutes === null) return "Never";
  if (minutes === 60) return "1 hour";
  return minutes % 60 === 0 ? `${minutes / 60} hours` : `${minutes} minutes`;
}

// Ends the session after the technician has been idle in it for the chosen
// time; only the viewer enforces the company's policy. A port of the native
// viewer's remote/src/idle_disconnect.rs.
export class IdleDisconnect {
  readonly policy: IdleDisconnectPolicy;
  // This session's choice: undefined follows the policy, null never
  // disconnects.
  #choice: number | null | undefined = undefined;
  #lastActivity: number;

  constructor(policy: IdleDisconnectPolicy, now: number) {
    this.policy = policy;
    this.#lastActivity = now;
  }

  // The idle time in force, in minutes; null never disconnects.
  get minutes(): number | null {
    return this.policy.allow_override && this.#choice !== undefined ? this.#choice : this.policy.minutes;
  }

  // Chooses the idle time for the rest of this session, when the company
  // allows it. Choosing counts as activity.
  choose(minutes: number | null, now: number) {
    if (!this.policy.allow_override) return;
    this.#choice = minutes;
    this.#lastActivity = now;
  }

  noteActivity(now: number) {
    this.#lastActivity = now;
  }

  // The idle time that has run out by `now`, if one has.
  expired(now: number): number | null {
    const minutes = this.minutes;
    return minutes !== null && now - this.#lastActivity >= minutes * 60_000 ? minutes : null;
  }
}

// The most characters the device types for "Type text"; a null character
// can't be typed.
export const MAX_TYPED_TEXT_CHARS = 5_000;

export function typedTextProblem(text: string): string | null {
  if (text.includes("\0")) return "The text contains a null character, which can’t be typed.";
  const characters = [...text].length;
  return characters > MAX_TYPED_TEXT_CHARS ? `The text has ${characters} characters, and at most ${MAX_TYPED_TEXT_CHARS} can be typed.` : null;
}

export type ConnectionPath = "direct" | "relay";

// The connection the browser uses, from its WebRTC statistics: the
// selected candidate pair's candidate types. Firefox has no transport
// report, so there the pair it marks selected counts.
export function connectionPath(stats: Iterable<Record<string, unknown>>): ConnectionPath | null {
  const reports = [...stats];
  const byId = new Map(reports.map((report) => [report.id, report]));
  const transport = reports.find((report) => report.type === "transport" && typeof report.selectedCandidatePairId === "string");
  const pair = transport
    ? byId.get(transport.selectedCandidatePairId)
    : reports.find((report) => report.type === "candidate-pair" && (report.selected === true || (report.nominated === true && report.state === "succeeded")));
  if (!pair) return null;
  const local = byId.get(pair.localCandidateId);
  const remote = byId.get(pair.remoteCandidateId);
  if (!local || !remote) return null;
  return local.candidateType === "relay" || remote.candidateType === "relay" ? "relay" : "direct";
}

export const QUALITY_LABELS: Record<QualityPreset, string> = {
  Auto: "Auto",
  Sharp: "Sharp: fewer frames, crisp text",
  Smooth: "Smooth: full frame rate",
};

// The order the quality menu lists them in.
export const QUALITY_ORDER: readonly QualityPreset[] = ["Auto", "Sharp", "Smooth"];

// The bandwidth limits the quality menu offers, no limit first, as
// `VideoQuality::BANDWIDTH_LIMITS` lists them.
export const BANDWIDTH_LIMITS: readonly (number | null)[] = [null, 10_000_000, 5_000_000, 2_000_000, 1_000_000];

// "2 Mbps" for a limit of 2,000,000 bits a second.
export function bandwidthLimitLabel(limit: number): string {
  return `${limit / 1_000_000} Mbps`;
}

export function sessionLabel(session: DesktopSession): string {
  if (session === "Console") return "Console";
  if (session === "Background") return "Background";
  if ("Rdp" in session) return `${session.Rdp.user} (remote desktop)`;
  return `${session.Graphical.user} (${session.Graphical.kind})`;
}

// A desktop whose user is being asked to accept the session, since `at`.
export type DesktopAsking = { who: string; remainingSeconds: number; refuseUnanswered: boolean; at: number };

// What the Agent says about a desktop whose user hasn't accepted the
// session: whom it asks now, or that they refused, which it says once.
export function desktopApproval({ session, state }: DesktopApproval, at: number): { asking: DesktopAsking | null; refusal: string | null } {
  const who = session === "Console" ? "the person at the computer" : sessionLabel(session);
  if (typeof state === "object") {
    const { remaining_seconds: remainingSeconds, refuse_unanswered: refuseUnanswered } = state.Waiting;
    return { asking: { who, remainingSeconds, refuseUnanswered, at }, refusal: null };
  }
  const refusal = state === "Declined" ? `Declined: ${who} did not accept this session on their desktop.`
    : state === "Unanswered" ? `No answer from ${who}, so this session can’t show their desktop.`
    : null;
  return { asking: null, refusal };
}

export function askingText({ who, remainingSeconds, refuseUnanswered, at }: DesktopAsking, now: number): string {
  const left = Math.max(0, Math.ceil(remainingSeconds - Math.max(0, now - at) / 1_000));
  return `Waiting for ${who} to accept. If nobody answers, their desktop ${refuseUnanswered ? "stays closed" : "opens"} in ${left} ${left === 1 ? "second" : "seconds"}. To cancel, choose another display or the one you are viewing.`;
}

const sameSession = (one: DesktopSession, two: DesktopSession) => JSON.stringify(one) === JSON.stringify(two);

export type DisplayChoice = { id: number; label: string; group: string };

// The displays to choose from: each desktop session's in turn, numbered
// within it, with "All displays" for the one that shows every monitor.
export function displayChoices(displays: readonly Display[]): DisplayChoice[] {
  const sessions: DesktopSession[] = [];
  for (const display of displays) if (!sessions.some((session) => sameSession(session, display.session))) sessions.push(display.session);
  return sessions.flatMap((session) => {
    let number = 0;
    return displays
      .filter((display) => sameSession(display.session, session))
      .map((display) => ({
        id: display.id,
        label: display.id === ALL_DISPLAYS_ID ? "All displays" : `Display ${++number}${display.primary ? " (main)" : ""}`,
        group: sessionLabel(session),
      }));
  });
}

// The CSS cursor that matches the device's, so the local pointer shows
// what the device's would.
export const CURSORS: Record<CursorShape, string> = {
  Default: "default",
  Text: "text",
  Wait: "wait",
  Crosshair: "crosshair",
  UpArrow: "default",
  ResizeNorthWestSouthEast: "nwse-resize",
  ResizeNorthEastSouthWest: "nesw-resize",
  ResizeWestEast: "ew-resize",
  ResizeNorthSouth: "ns-resize",
  Move: "move",
  NotAllowed: "not-allowed",
  Pointer: "pointer",
  Progress: "progress",
  Help: "help",
  Pin: "default",
  Person: "default",
};
