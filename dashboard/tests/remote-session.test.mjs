import assert from "node:assert/strict";
import test from "node:test";
import { RequestError } from "../lib/http.ts";
import { EMPTY_CHAT, MAX_CHAT_BYTES, MAX_TRANSCRIPT, appendMessage, chatTextProblem } from "../features/remote/chat.ts";
import {
  ClipboardError,
  ClipboardReceiver,
  MAX_CLIPBOARD_BYTES,
  MAX_CLIPBOARD_TEXT_BYTES,
  clipboardMessages,
  contentFrom,
  hasTextOfItsOwn,
  leftOutProblem,
  limited,
  sameContent,
} from "../features/remote/clipboard.ts";
import { Rate, candidateLabel, diagnosticsLines, formatBytes, formatDuration, networkStats } from "../features/remote/diagnostics.ts";
import { Latency } from "../features/remote/latency.ts";
import { isFinal, pollInterval, runOutcome } from "../features/remote/session-tools.ts";
import { isPasteShortcut, pasteChord } from "../features/remote/viewer-input.ts";

const text = (value) => ({ text: value, html: null, image: null, left_out: null });
const image = (width, height, fill = 7) => ({ width, height, rgba: new Uint8Array(width * height * 4).fill(fill) });

test("plain text goes in one message, anything else in chunks that come back together", () => {
  assert.deepEqual(clipboardMessages(text("hello")), [{ Clipboard: { text: "hello" } }]);
  const receiver = new ClipboardReceiver();
  assert.deepEqual(receiver.receive({ Clipboard: { text: "hello" } }), text("hello"));

  const rich = { text: "bold", html: "<b>bold</b>", image: image(200, 100), left_out: null };
  const messages = clipboardMessages(rich);
  assert.ok(messages.length > 1);
  assert.ok(messages.every((message) => "ClipboardChunk" in message));
  for (const message of messages.slice(0, -1)) assert.equal(receiver.receive(message), null);
  const received = receiver.receive(messages.at(-1));
  assert.ok(sameContent(received, rich));

  // Long text goes as chunks too.
  const long = text("x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1));
  assert.ok(clipboardMessages(long).every((message) => "ClipboardChunk" in message));

  // A chunk out of place starts over.
  assert.throws(() => receiver.receive(messages[1]), ClipboardError);
  assert.equal(receiver.receive(messages[0]), null);
  assert.throws(() => receiver.receive({ Clipboard: { text: "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1) } }), ClipboardError);
});

test("a copy too large for the session leaves out its image first", () => {
  const big = image(3000, 3000);
  assert.ok(big.rgba.length > MAX_CLIPBOARD_BYTES);
  const withoutImage = limited({ text: "caption", html: null, image: big, left_out: null });
  assert.deepEqual(withoutImage.left_out, { bytes: big.rgba.length + 7, image: [3000, 3000] });
  assert.equal(withoutImage.image, null);
  assert.equal(withoutImage.text, "caption");
  assert.equal(
    leftOutProblem(withoutImage),
    "the copy is 34.3 MB, more than the 32 MB a session’s clipboard carries, so its 3000 × 3000 image was not sent, only the rest of it",
  );
  const nothing = limited({ text: null, html: null, image: big, left_out: null });
  assert.equal(leftOutProblem(nothing), "the copied 3000 × 3000 image is 34.3 MB, more than the 32 MB a session’s clipboard carries, so it was not sent");
  assert.equal(leftOutProblem(text("fine")), null);
  // What is left out still says so on the device.
  assert.ok(clipboardMessages(withoutImage).every((message) => "ClipboardChunk" in message));
});

test("an image that only illustrates rich text isn't the copy", () => {
  assert.equal(hasTextOfItsOwn("<img src=x>"), false);
  assert.equal(hasTextOfItsOwn("<!-- <p>no</p> --><style>p{}</style><img src=x>&nbsp;"), false);
  assert.equal(hasTextOfItsOwn("<p>Hello <img src=x></p>"), true);
  const picture = image(2, 2);
  assert.equal(contentFrom("Hello", "<p>Hello</p>", picture).image, null);
  assert.equal(contentFrom(null, "<img src=x>", picture).image, picture);
  assert.equal(contentFrom("", "", null), null);
  assert.equal(sameContent(text("a"), text("a")), true);
  assert.equal(sameContent({ ...text(null), image: image(2, 2, 1) }, { ...text(null), image: image(2, 2, 2) }), false);
  assert.equal(sameContent(null, null), true);
  assert.equal(sameContent(text("a"), null), false);
});

test("chat messages are checked as the Agent checks them, and unread ones counted", () => {
  assert.equal(chatTextProblem("  "), "Write a message first.");
  assert.equal(chatTextProblem("a\0b"), "The message has a character the device can’t show.");
  assert.equal(chatTextProblem("é".repeat(MAX_CHAT_BYTES / 2)), null);
  assert.equal(chatTextProblem("é".repeat(MAX_CHAT_BYTES / 2 + 1)), "The message is too long by 2 bytes.");

  let chat = appendMessage(EMPTY_CHAT, false, "Hi, I’m here", 1);
  chat = appendMessage(chat, true, "Thanks", 2);
  assert.equal(chat.unread, 1);
  assert.deepEqual(chat.messages.map((message) => [message.outgoing, message.text]), [[false, "Hi, I’m here"], [true, "Thanks"]]);
  assert.equal(appendMessage({ ...chat, open: true }, false, "Seen", 3).unread, 1);
  for (let index = 0; index < MAX_TRANSCRIPT + 5; index += 1) chat = appendMessage(chat, true, String(index), index);
  assert.equal(chat.messages.length, MAX_TRANSCRIPT);
  assert.equal(chat.messages.at(-1).text, String(MAX_TRANSCRIPT + 4));
});

test("the paste shortcut is the technician's computer's, and the device gets its own", () => {
  const keys = (code, modifiers = {}) => ({ code, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...modifiers });
  assert.equal(isPasteShortcut(keys("KeyV", { ctrlKey: true }), false), true);
  assert.equal(isPasteShortcut(keys("KeyV", { metaKey: true }), true), true);
  assert.equal(isPasteShortcut(keys("KeyV", { ctrlKey: true }), true), false);
  assert.equal(isPasteShortcut(keys("KeyV", { ctrlKey: true, altKey: true }), false), false);
  assert.equal(isPasteShortcut(keys("Insert", { shiftKey: true }), false), true);
  assert.equal(isPasteShortcut(keys("KeyC", { ctrlKey: true }), false), false);

  const key = (scan_code, extended, pressed) => ({ Key: { display_id: 3, scan_code, extended, pressed } });
  // Ctrl held for the shortcut, and Caps Lock on: Ctrl is let go and pressed
  // again around the device's Ctrl+V.
  assert.deepEqual(pasteChord(3, "windows", [[0x1d, false], [0x3a, false], [0x2f, false]]), [
    key(0x1d, false, false),
    key(0x1d, false, true),
    key(0x2f, false, true),
    key(0x2f, false, false),
    key(0x1d, false, false),
    key(0x1d, false, true),
  ]);
  // A Mac pastes with Command, the Windows key's place.
  assert.deepEqual(pasteChord(3, "macos", []), [key(0x5b, true, true), key(0x2f, false, true), key(0x2f, false, false), key(0x5b, true, false)]);
});

test("diagnostics describe the route WebRTC chose", () => {
  const reports = [
    { id: "T", type: "transport", selectedCandidatePairId: "P", bytesReceived: 2_048, packetsReceived: 3 },
    { id: "P", type: "candidate-pair", localCandidateId: "L", remoteCandidateId: "R", currentRoundTripTime: 0.0425, availableIncomingBitrate: 5_000_000 },
    { id: "L", type: "local-candidate", candidateType: "relay", protocol: "udp", address: "203.0.113.4", port: 443, relayProtocol: "tls" },
    { id: "R", type: "remote-candidate", candidateType: "srflx", protocol: "udp", address: "2001:db8::1", port: 5000 },
  ];
  const stats = networkStats(reports, "connected");
  assert.deepEqual(stats, {
    state: "connected",
    local: { type: "relay", protocol: "udp", address: "203.0.113.4:443", relayProtocol: "tls" },
    remote: { type: "srflx", protocol: "udp", address: "[2001:db8::1]:5000", relayProtocol: null },
    rttMs: 42.5,
    availableBps: 5_000_000,
    bytes: 2_048,
    packets: 3,
  });
  assert.equal(candidateLabel(stats.local), "relay via TURN over TLS 203.0.113.4:443");
  assert.equal(candidateLabel(stats.remote), "srflx/udp [2001:db8::1]:5000");
  assert.equal(candidateLabel(null), "--");
  // Firefox marks the pair it chose instead.
  const firefox = networkStats([{ ...reports[1], selected: true }, reports[2], reports[3]], "connected");
  assert.equal(firefox.local.address, "203.0.113.4:443");

  const rate = new Rate();
  assert.equal(rate.update(1_000, 10), null);
  assert.equal(rate.update(1_500, 40), 60);
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(1_536), "1.5 KiB");
  assert.equal(formatBytes(3 * 1024 ** 2), "3.00 MiB");
  assert.equal(formatDuration(3_725_000), "01:02:05");

  const lines = diagnosticsLines({
    sessionId: "s1",
    uptimeMs: 65_000,
    network: stats,
    receiveBps: 4_000_000,
    channels: "control-v5=open video-v1=open",
    display: "Display 1 1920×1080",
    stream: "1920×1080 @ 30 fps, 6.0 Mbps",
    codec: "hev1.1.6.L120.90",
    fps: { receive: 30, decode: 29.5, draw: null },
    frames: { received: 100, drawn: 98 },
    drops: { incomplete: 1, stale: 2, skipped: 3, restarts: 0 },
    packets: { duplicate: 0, invalid: 0 },
    latency: new Latency().report(0),
    audio: "off",
  });
  assert.equal(lines[0], "Session: s1  Uptime: 00:01:05");
  assert.equal(lines[2], "Local: relay via TURN over TLS 203.0.113.4:443");
  assert.equal(lines[5], "ICE RTT: 42.5 ms  Bandwidth: receive=4.00 Mbps available=5.00 Mbps");
  assert.equal(lines[9], "FPS: receive=30.0 decode=29.5 present=--");
  assert.equal(lines[11], "Drops: network=1 stale=2 decoder restarts=0 skipped draws=3");
  assert.ok(lines.includes("  Capture to drawn: -- (waiting to compare the clocks)"));
  assert.equal(lines.at(-1), "Audio: off");
});

test("the toolbox follows runs quickly at first, and stops on a final answer", () => {
  assert.equal(pollInterval(0), 1_000);
  assert.equal(pollInterval(14_999), 1_000);
  assert.equal(pollInterval(15_000), 3_000);
  assert.equal(isFinal(new RequestError("gone", 410)), true);
  assert.equal(isFinal(new RequestError("busy", 503)), false);
  assert.equal(isFinal(new Error("offline")), false);
  assert.equal(runOutcome({ status: "completed", exit_code: 0 }), "exit code 0");
  assert.equal(runOutcome({ status: "completed" }), "finished");
  assert.equal(runOutcome({ status: "pending" }), "running");
  assert.equal(runOutcome({ status: "lost" }), "no result");
});
