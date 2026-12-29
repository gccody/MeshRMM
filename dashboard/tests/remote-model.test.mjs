import assert from "node:assert/strict";
import test from "node:test";
import { remotePagePath, unsupportedReason } from "../features/remote/links.ts";
import {
  Backoff,
  IdleDisconnect,
  MAX_TYPED_TEXT_CHARS,
  RECONNECT_TITLES,
  STARTUP_ATTEMPTS,
  STARTUP_DEADLINE_MS,
  askingText,
  candidateInit,
  candidateSignal,
  connectionPath,
  desktopApproval,
  displayChoices,
  disposition,
  clipboardSyncLabel,
  effective,
  failureText,
  grantChangeNotice,
  idleLabel,
  parseBootstrap,
  parseSignal,
  reconnectReason,
  reconnectTitle,
  resumeFailureReason,
  resumeSocketUrl,
  sessionLabel,
  signalErrorText,
  signalProtocols,
  signalSocketUrl,
  typedTextProblem,
  VIEW_ONLY_GRANT,
} from "../features/remote/model.ts";
import { ALL_DISPLAYS_ID } from "../features/remote/protocol.ts";

test("the page's address names the device, and the background when asked", () => {
  assert.equal(remotePagePath("3f2a"), "/remote?id=3f2a");
  assert.equal(remotePagePath("3f2a", true), "/remote?id=3f2a&mode=background");
  assert.equal(new URL(remotePagePath("a&b=c"), "https://x.example").searchParams.get("id"), "a&b=c");
});

test("a browser without WebRTC, video decoding or HTTPS can't be a viewer", () => {
  const supported = { RTCPeerConnection: class {}, VideoDecoder: class {}, isSecureContext: true };
  assert.equal(unsupportedReason(supported), null);
  assert.match(unsupportedReason({ ...supported, isSecureContext: false }), /HTTPS/);
  assert.match(unsupportedReason({ ...supported, RTCPeerConnection: undefined }), /WebRTC/);
  assert.match(unsupportedReason({ ...supported, VideoDecoder: undefined }), /decode video/);
});

test("signaling goes to the website's own host, with the token as a subprotocol", () => {
  assert.equal(signalSocketUrl({ protocol: "https:", host: "rmm.example.com" }, "s 1"), "wss://rmm.example.com/v1/remote/sessions/s%201/signal?role=client");
  assert.equal(signalSocketUrl({ protocol: "http:", host: "localhost:5173" }, "s"), "ws://localhost:5173/v1/remote/sessions/s/signal?role=client");
  assert.equal(resumeSocketUrl({ protocol: "https:", host: "rmm.example.com" }, "s 1"), "wss://rmm.example.com/v1/remote/sessions/s%201/resume");
  assert.deepEqual(signalProtocols("abc"), ["meshrmm.signal", "meshrmm.token.abc"]);
});

const BOOTSTRAP = {
  session_id: "s",
  signaling_token: "t",
  expires_at_unix_ms: 1_700_000_000_000,
  ice_servers: [
    { urls: ["turn:rmm.example.com:3478?transport=udp", 7, ""], username: "u", credential: "c" },
    "junk",
    { urls: "stun:x" },
    { urls: [] },
    { urls: [""] },
    { username: "u" },
  ],
  start_in_background: true,
  idle_policy: { enabled: false, allow_override: false },
  idle_disconnect: { minutes: 30, allow_override: false },
  clear_clipboard_policy: { enabled: true, allow_override: true },
  display_border: false,
  grant: { control: true, clipboard_to_device: true, clipboard_from_device: false, files_to_device: true, files_from_device: false, background: false },
};

test("a bootstrap keeps what the browser can use", () => {
  // RTCPeerConnection refuses an ICE server without addresses.
  assert.deepEqual(parseBootstrap(BOOTSTRAP), {
    ...BOOTSTRAP,
    ice_servers: [{ urls: ["turn:rmm.example.com:3478?transport=udp"], username: "u", credential: "c" }, { urls: ["stun:x"] }],
  });
});

test("a bootstrap without policies gets the defaults", () => {
  const bootstrap = parseBootstrap({ session_id: "s", signaling_token: "t", ice_servers: [], idle_disconnect: { minutes: 2.5 } });
  assert.equal(bootstrap.start_in_background, false);
  assert.deepEqual(bootstrap.idle_policy, { enabled: true, allow_override: true });
  assert.deepEqual(bootstrap.clear_clipboard_policy, { enabled: true, allow_override: true });
  assert.deepEqual(bootstrap.idle_disconnect, { minutes: null, allow_override: true });
  assert.equal(bootstrap.display_border, true);
  // What the server doesn't grant is not granted.
  assert.deepEqual(bootstrap.grant, VIEW_ONLY_GRANT);
  assert.equal(parseBootstrap({ ...BOOTSTRAP, idle_disconnect: { minutes: 0 } }).idle_disconnect.minutes, null);
});

test("a role change says what is off now", () => {
  const full = { control: true, clipboard_to_device: true, clipboard_from_device: true, files_to_device: true, files_from_device: true, background: true };
  assert.equal(grantChangeNotice(full, { ...full }), null);
  assert.equal(grantChangeNotice(VIEW_ONLY_GRANT, full), "Your permissions for this device changed.");
  assert.equal(
    grantChangeNotice(full, { ...full, control: false, background: false }),
    "Your permissions for this device changed. Your role lets you view this device, not control it.",
  );
});

test("the clipboard setting says which way it works", () => {
  const both = { ...VIEW_ONLY_GRANT, clipboard_to_device: true, clipboard_from_device: true };
  assert.equal(clipboardSyncLabel(both), "Sync the clipboard");
  assert.match(clipboardSyncLabel({ ...both, clipboard_from_device: false }), /to the device only/);
  assert.match(clipboardSyncLabel({ ...both, clipboard_to_device: false }), /from the device only/);
  assert.match(clipboardSyncLabel(VIEW_ONLY_GRANT), /not allowed by your role/);
});

test("an answer with no session isn't a bootstrap", () => {
  assert.throws(() => parseBootstrap(null), /no remote session/);
  assert.throws(() => parseBootstrap({ ...BOOTSTRAP, session_id: 1 }), /no remote session/);
  assert.throws(() => parseBootstrap({ ...BOOTSTRAP, ice_servers: undefined }), /no remote session/);
});

test("a technician's choice holds only where the company allows one", () => {
  assert.equal(effective({ enabled: true, allow_override: true }, false), false);
  assert.equal(effective({ enabled: true, allow_override: true }, null), true);
  assert.equal(effective({ enabled: true, allow_override: false }, false), true);
});

test("signals are read as the Agent and server send them", () => {
  assert.deepEqual(parseSignal('{"type":"offer","sdp":"v=0"}'), { type: "offer", sdp: "v=0" });
  assert.deepEqual(parseSignal('{"type":"ice_candidate","candidate":"candidate:1","sdp_mid":"0","sdp_mline_index":0}'), {
    type: "ice_candidate",
    candidate: "candidate:1",
    sdp_mid: "0",
    sdp_mline_index: 0,
  });
  assert.deepEqual(parseSignal('{"type":"ready"}'), { type: "ready" });
  assert.deepEqual(parseSignal('{"type":"ice_complete"}'), { type: "ice_complete" });
  assert.deepEqual(parseSignal('{"type":"peer_left"}'), { type: "peer_left" });
  assert.deepEqual(parseSignal('{"type":"awaiting_approval","remaining_seconds":25,"refuse_unanswered":true}'), {
    type: "awaiting_approval",
    remaining_seconds: 25,
    refuse_unanswered: true,
  });
  assert.deepEqual(parseSignal('{"type":"error","message":"declined","code":"connection_declined"}'), {
    type: "error",
    message: "declined",
    code: "connection_declined",
  });
});

test("signals the browser doesn't act on are ignored", () => {
  for (const text of ["not json", "[]", "null", '{"type":"offer"}', '{"type":"ice_candidate"}', '{"type":"answer","sdp":"v=0"}']) {
    assert.equal(parseSignal(text), null, text);
  }
});

test("the browser's candidates leave out what it doesn't know", () => {
  assert.deepEqual(candidateSignal({ candidate: "candidate:1", sdpMid: "0", sdpMLineIndex: 0, usernameFragment: null }), {
    type: "ice_candidate",
    candidate: "candidate:1",
    sdp_mid: "0",
    sdp_mline_index: 0,
  });
  // The end-of-candidates candidate of some browsers.
  assert.deepEqual(candidateSignal({ candidate: "" }), { type: "ice_candidate", candidate: "" });
});

test("an Agent candidate without a media section goes to the data channels'", () => {
  assert.deepEqual(candidateInit({ type: "ice_candidate", candidate: "candidate:1" }), {
    candidate: "candidate:1",
    sdpMid: null,
    sdpMLineIndex: 0,
    usernameFragment: null,
  });
  assert.deepEqual(candidateInit({ type: "ice_candidate", candidate: "candidate:1", sdp_mid: "data", username_fragment: "f" }), {
    candidate: "candidate:1",
    sdpMid: "data",
    sdpMLineIndex: null,
    usernameFragment: "f",
  });
});

test("an ended, superseded, unsupported or idle session isn't retried", () => {
  for (const failure of [{ kind: "ended", reason: "" }, { kind: "superseded" }, { kind: "unsupported", message: "" }, { kind: "idle", minutes: 5 }]) {
    assert.equal(disposition(failure, true, 0, 0), "terminal", failure.kind);
  }
  for (const code of ["identity_mismatch", "connection_declined", "connection_unanswered"]) {
    assert.equal(disposition({ kind: "agent", message: "", code }, true, 0, 0), "terminal", code);
  }
});

test("a device waiting for user action or missing an encoder stops only the initial connection", () => {
  for (const code of ["video_encoder_unavailable", "no_mutual_profile", "screen_recording_denied", "sign_in_required"]) {
    assert.equal(disposition({ kind: "agent", message: "", code }, false, 0, 0), "terminal", code);
    assert.equal(disposition({ kind: "agent", message: "", code }, true, 0, 0), "retry", code);
  }
});

test("a session that has shown video reconnects until it ends", () => {
  assert.equal(disposition({ kind: "signaling_lost" }, true, 100, 3_600_000), "retry");
  assert.equal(disposition({ kind: "agent_left" }, true, 100, 3_600_000), "retry");
});

test("a session that never started gives up after three attempts or a minute", () => {
  const failure = { kind: "peer_failed", connected: false };
  assert.equal(disposition(failure, false, STARTUP_ATTEMPTS - 1, 0), "retry");
  assert.equal(disposition(failure, false, STARTUP_ATTEMPTS, 0), "give_up");
  assert.equal(disposition(failure, false, 1, STARTUP_DEADLINE_MS - 1), "retry");
  assert.equal(disposition(failure, false, 1, STARTUP_DEADLINE_MS), "give_up");
});

test("the page says why it reconnects, as the native viewer does", () => {
  assert.equal(reconnectReason({ kind: "agent_left" }), "device_unavailable");
  assert.equal(reconnectReason({ kind: "no_video", offerReceived: false, connected: false }), "device_unavailable");
  assert.equal(reconnectReason({ kind: "no_video", offerReceived: true, connected: true }), "device_unavailable");
  // The device answered, but no connection opened: the network's doing.
  assert.equal(reconnectReason({ kind: "no_video", offerReceived: true, connected: false }), "interrupted");
  assert.equal(reconnectReason({ kind: "signaling_lost" }), "server_lost");
  assert.equal(reconnectReason({ kind: "peer_failed", connected: true }), "interrupted");
  assert.equal(reconnectReason({ kind: "control_closed" }), "video_restarting");
  assert.equal(reconnectReason({ kind: "video_failed", message: "" }), "video_restarting");
  assert.equal(RECONNECT_TITLES.device_unavailable, "The device is restarting or offline");
  assert.equal(RECONNECT_TITLES.video_restarting, "Restarting the device’s display");
});

test("reconnect explains a requested restart until video returns, giving a server outage priority", () => {
  assert.equal(reconnectTitle("interrupted", false, "normal"), "Restarting the remote computer…");
  assert.equal(reconnectTitle("device_unavailable", true, "safe"), "Restarting in Safe Mode with Networking…");
  assert.equal(reconnectTitle("server_lost", false, "safe"), RECONNECT_TITLES.server_lost);
  assert.equal(reconnectTitle("interrupted", false), RECONNECT_TITLES.device_unavailable);
  assert.equal(reconnectTitle("interrupted", true), RECONNECT_TITLES.interrupted);
});

test("a refused resume says when the device is out of reach", () => {
  // The server answers 409 for a device that is offline.
  assert.equal(resumeFailureReason(409), "device_unavailable");
  assert.equal(resumeFailureReason(500), "device_unavailable");
  assert.equal(resumeFailureReason(503), "device_unavailable");
  assert.equal(resumeFailureReason(429), null);
});

test("failures explain themselves, with network advice where it can help", () => {
  assert.match(failureText({ kind: "peer_failed", connected: false }), /UDP.*HTTPS/s);
  assert.equal(failureText({ kind: "peer_failed", connected: true }), "The connection to the device was lost.");
  assert.match(failureText({ kind: "no_video", offerReceived: true, connected: false }), /UDP/);
  assert.match(failureText({ kind: "no_video", offerReceived: false, connected: false }), /didn’t answer/);
  assert.equal(failureText({ kind: "no_video", offerReceived: true, connected: true }), "The device’s video didn’t start.");
  assert.equal(failureText({ kind: "ended", reason: " ended by an administrator " }), "The session ended: ended by an administrator.");
  assert.equal(failureText({ kind: "ended", reason: "The technician ended the support session." }), "The technician ended the support session.");
  assert.equal(failureText({ kind: "ended", reason: "" }), "The session has ended.");
  assert.equal(failureText({ kind: "ended", reason: "the remote session has ended" }), "The session has ended.");
  assert.equal(failureText({ kind: "idle", minutes: 60 }), "The session was disconnected after 1 hour of inactivity.");
  assert.equal(failureText({ kind: "video_failed", message: "Decoding failed." }), "Decoding failed.");
});

test("the Agent's errors read as sentences", () => {
  assert.equal(signalErrorText("whatever", "connection_declined"), "The person at the device declined the connection.");
  assert.equal(signalErrorText("whatever", "connection_unanswered"), "Nobody at the device answered the request to connect, so it was refused.");
  assert.match(signalErrorText("", "no_mutual_profile"), /Remote app/);
  assert.equal(signalErrorText("the display went away", undefined), "The display went away.");
  assert.equal(signalErrorText("Stopped!", undefined), "Stopped!");
  assert.equal(signalErrorText("  ", undefined), "The device ended the session.");
});

test("reconnects wait 1, 2, 4 and 8 seconds, then 15, until reset", () => {
  const backoff = new Backoff();
  assert.deepEqual([1, 2, 3, 4, 5, 6].map(() => backoff.delay()), [1_000, 2_000, 4_000, 8_000, 15_000, 15_000]);
  backoff.reset();
  assert.equal(backoff.delay(), 1_000);
});

test("idle times read as people say them", () => {
  assert.equal(idleLabel(null), "Never");
  assert.equal(idleLabel(5), "5 minutes");
  assert.equal(idleLabel(60), "1 hour");
  assert.equal(idleLabel(120), "2 hours");
  assert.equal(idleLabel(90), "90 minutes");
});

test("an idle session disconnects after the company's time", () => {
  const idle = new IdleDisconnect({ minutes: 10, allow_override: false }, 0);
  assert.equal(idle.minutes, 10);
  assert.equal(idle.expired(599_999), null);
  idle.noteActivity(300_000);
  assert.equal(idle.expired(600_000), null);
  assert.equal(idle.expired(900_000), 10);
  // The company's time can't be changed.
  idle.choose(null, 900_000);
  assert.equal(idle.minutes, 10);
  assert.equal(idle.expired(900_000), 10);
});

test("a technician may choose another idle time where the company allows", () => {
  const idle = new IdleDisconnect({ minutes: 10, allow_override: true }, 0);
  idle.choose(5, 60_000);
  assert.equal(idle.minutes, 5);
  assert.equal(idle.expired(359_999), null);
  assert.equal(idle.expired(360_000), 5);
  idle.choose(null, 400_000);
  assert.equal(idle.minutes, null);
  assert.equal(idle.expired(Number.MAX_SAFE_INTEGER), null);
  // With no company time, a session never disconnects unless one is chosen.
  assert.equal(new IdleDisconnect({ minutes: null, allow_override: true }, 0).expired(Number.MAX_SAFE_INTEGER), null);
});

test("typed text has no null characters and at most 5000 characters", () => {
  assert.equal(typedTextProblem("hello"), null);
  assert.match(typedTextProblem("a\0b"), /null character/);
  // Characters, not UTF-16 units, as the device counts them.
  assert.equal(typedTextProblem("😀".repeat(MAX_TYPED_TEXT_CHARS)), null);
  assert.equal(typedTextProblem("a".repeat(MAX_TYPED_TEXT_CHARS + 1)), "The text has 5001 characters, and at most 5000 can be typed.");
});

const candidates = (local, remote) => [
  { id: "L", type: "local-candidate", candidateType: local },
  { id: "R", type: "remote-candidate", candidateType: remote },
];

test("the connection path comes from the selected candidate pair", () => {
  const pair = { id: "P", type: "candidate-pair", localCandidateId: "L", remoteCandidateId: "R" };
  const transport = { id: "T", type: "transport", selectedCandidatePairId: "P" };
  assert.equal(connectionPath([transport, pair, ...candidates("host", "srflx")]), "direct");
  assert.equal(connectionPath([transport, pair, ...candidates("relay", "host")]), "relay");
  assert.equal(connectionPath([transport, pair, ...candidates("host", "relay")]), "relay");
  // Firefox marks the pair instead.
  assert.equal(connectionPath([{ ...pair, selected: true }, ...candidates("srflx", "prflx")]), "direct");
  assert.equal(connectionPath([{ ...pair, nominated: true, state: "succeeded" }, ...candidates("relay", "host")]), "relay");
  assert.equal(connectionPath([{ ...pair, nominated: true, state: "in-progress" }, ...candidates("host", "host")]), null);
  assert.equal(connectionPath([transport, ...candidates("host", "host")]), null);
  assert.equal(connectionPath([]), null);
});

test("displays are listed by desktop session, numbered within each", () => {
  const rdp = { Rdp: { id: 2, user: "alice" } };
  const displays = [
    { id: 1, primary: false, session: "Console" },
    { id: 2, primary: true, session: "Console" },
    { id: ALL_DISPLAYS_ID, primary: false, session: "Console" },
    { id: 7, primary: true, session: rdp },
  ];
  assert.deepEqual(displayChoices(displays), [
    { id: 1, label: "Display 1", group: "Console" },
    { id: 2, label: "Display 2 (main)", group: "Console" },
    { id: ALL_DISPLAYS_ID, label: "All displays", group: "Console" },
    { id: 7, label: "Display 1 (main)", group: "alice (remote desktop)" },
  ]);
  assert.equal(sessionLabel("Background"), "Background");
  assert.equal(sessionLabel({ Graphical: { id: "c2", user: "bob", kind: "wayland" } }), "bob (wayland)");
});

test("a device at its sign-in screen says so", () => {
  assert.match(signalErrorText("the device shows its sign-in screen", "sign_in_required"), /sign-in screen.*Someone has to sign in at the device/);
  assert.equal(disposition({ kind: "agent", message: "", code: "sign_in_required" }, true, 0, 0), "retry");
});

test("a Mac that doesn't let the Agent record its screen says so", () => {
  assert.match(signalErrorText("not allowed", "screen_recording_denied"), /Someone at the Mac has to allow it in System Settings/);
  assert.equal(disposition({ kind: "agent", message: "", code: "screen_recording_denied" }, true, 0, 0), "retry");
});

test("a desktop whose user is asked counts down, and a refusal is said once", () => {
  const bob = { Rdp: { id: 3, user: "bob" } };
  const waiting = (refuse_unanswered, session = bob) => desktopApproval({ session, state: { Waiting: { remaining_seconds: 30, refuse_unanswered } } }, 1_000);
  assert.equal(waiting(true).refusal, null);
  assert.equal(
    askingText(waiting(true).asking, 1_000),
    "Waiting for bob (remote desktop) to accept. If nobody answers, their desktop stays closed in 30 seconds. To cancel, choose another display or the one you are viewing.",
  );
  assert.match(askingText(waiting(false, "Console").asking, 30_000), /^Waiting for the person at the computer to accept\. .* opens in 1 second\./u);
  assert.match(askingText(waiting(false).asking, 99_000), / in 0 seconds\./u);
  assert.deepEqual(desktopApproval({ session: bob, state: "Declined" }, 0), { asking: null, refusal: "Declined: bob (remote desktop) did not accept this session on their desktop." });
  assert.match(desktopApproval({ session: bob, state: "Unanswered" }, 0).refusal, /^No answer from bob/u);
  assert.deepEqual(desktopApproval({ session: bob, state: "Over" }, 0), { asking: null, refusal: null });
});
