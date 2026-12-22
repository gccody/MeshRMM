import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { decodeClipboard, decodeMessage, encodeClipboard, encodeMessage } from "../features/remote/protocol.ts";

// The fixtures the Rust protocol crate checks too
// (agent/protocol/tests/web_viewer.rs): each message, and each clipboard
// content, as serde_json writes it, and its postcard bytes.
const fixture = (name) => JSON.parse(readFileSync(new URL(`../../agent/protocol/tests/fixtures/${name}`, import.meta.url), "utf8"));
const entries = fixture("web-viewer-messages.json");
const clipboards = fixture("web-viewer-clipboard.json");

const hex = (bytes) => Buffer.from(bytes).toString("hex");
const fromHex = (text) => Uint8Array.from(Buffer.from(text, "hex"));
const kind = (message) => (typeof message === "string" ? message : Object.keys(message)[0]);

// serde_json writes a Vec<u8> as an array of numbers and a u64 as a number;
// the codec takes and gives byte strings as Uint8Array, and a file
// transfer's id as a bigint.
const BYTE_FIELDS = new Set(["data", "sha256", "rgba"]);
function revive(value, key = "", transfer = false) {
  if (Array.isArray(value)) return BYTE_FIELDS.has(key) ? Uint8Array.from(value) : value.map((item) => revive(item, "", transfer));
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([name, item]) => [name, revive(item, name, transfer || name === "FileTransfer")]));
  }
  return transfer && key === "id" ? BigInt(value) : value;
}
const plain = (value) =>
  JSON.parse(JSON.stringify(value, (_, item) => (item instanceof Uint8Array ? Array.from(item) : typeof item === "bigint" ? Number(item) : item)));

test("the browser viewer writes each message as the Agent reads it", () => {
  for (const { message, postcard } of entries) {
    assert.equal(hex(encodeMessage(revive(message))), postcard, JSON.stringify(message));
  }
});

test("the browser viewer reads each message as the Agent writes it", () => {
  for (const { message, postcard } of entries) {
    const decoded = decodeMessage(fromHex(postcard));
    assert.deepEqual(plain(decoded), message);
    assert.deepEqual(decoded, revive(message));
  }
});

test("the browser viewer writes and reads clipboard contents as the Agent does", () => {
  for (const { content, postcard } of clipboards) {
    assert.equal(hex(encodeClipboard(revive(content))), postcard, JSON.stringify(content));
    assert.deepEqual(plain(decodeClipboard(fromHex(postcard))), content);
  }
});

test("a file transfer's id keeps all 64 bits", () => {
  // Agents and viewers number transfers with the time in nanoseconds, past
  // what a JavaScript number holds exactly.
  for (const id of [1_800_000_000_123_456_789n, 2n ** 64n - 1n]) {
    const message = { FileTransfer: { Ack: { id } } };
    assert.deepEqual(decodeMessage(encodeMessage(message)), message);
  }
  assert.equal(hex(encodeMessage({ FileTransfer: { Finish: { id: 2n ** 64n - 1n } } })), "1306ffffffffffffffffff01");
});

test("the fixture has every kind of message the browser viewer handles", () => {
  const covered = new Set(entries.map(({ message }) => kind(message)));
  for (const name of [
    "DeviceState", "DisplayConfiguration", "DisplayCatalog", "CursorShape", "MaintenanceState", "MaintenanceError", "Typing",
    "AgentPointerDisplay", "CredentialState", "Stop", "Clipboard", "ClipboardChunk", "Chat", "ChatAvailable", "FileTransfer",
    "ServiceChannelReady", "ViewerCapabilities", "SetAudio", "RequestKeyframe", "SelectDisplay", "Input", "StopTyping", "SetQuality",
    "SetChroma", "VideoProfileRejected", "SendSecureAttention", "SetVideoPaused", "SetPreventIdleLock", "SetSessionCloseAction",
    "SetClearClipboardOnClose", "SetDisplayBorder", "SetWallpaperHidden", "SetRecording", "SetCursorCapture", "SetHeadlessResolution",
    "SetAgentInputBlocked", "SetBlackout", "PromptForCredentials", "AutofillCredentials", "ForgetCredentials", "Annotate", "Restart",
    "Switching",
  ]) {
    assert.ok(covered.has(name), name);
  }
  const inner = (outer) => new Set(entries.filter(({ message }) => kind(message) === outer).map(({ message }) => kind(message[outer])));
  assert.deepEqual([...inner("Input")].sort(), ["Key", "PointerButton", "PointerButtonAt", "PointerMove", "TypeText", "Wheel", "WheelAt"]);
  assert.deepEqual(
    [...inner("FileTransfer")].sort(),
    ["Ack", "Available", "Begin", "Chunk", "EndEntry", "Entry", "Error", "Finish", "Pick", "Totals"],
  );
  assert.deepEqual([...inner("Annotate")].sort(), ["Clear", "Extend", "Start"]);
});

test("messages the browser viewer doesn't handle are skipped", () => {
  // SetBitrate (5), Stats (6), and a kind newer than this viewer (200, a
  // two-byte index).
  assert.equal(decodeMessage(Uint8Array.of(5, 0x80, 0x01)), null);
  assert.equal(decodeMessage(Uint8Array.of(6)), null);
  assert.equal(decodeMessage(Uint8Array.of(0xc8, 0x01, 1, 2, 3)), null);
});

test("malformed messages are errors", () => {
  // Cut short, with bytes left over, a boolean of 2, a string that isn't
  // UTF-8, and an integer too long for its type.
  for (const bytes of [
    [42, 0], // DeviceState without safe_mode
    [42, 0, 0, 0],
    [45, 2],
    [23, 1, 0xff],
    [4, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01],
    [4, 0x80, 0x80, 0x80, 0x80, 0x10], // u32 overflow
  ]) {
    assert.throws(() => decodeMessage(Uint8Array.from(bytes)), JSON.stringify(bytes));
  }
});

test("values out of range are refused rather than wrapped", () => {
  const input = (fields) => ({ Input: { PointerMove: { display_id: 1, x: 0, y: 0, ...fields } } });
  assert.throws(() => encodeMessage(input({ x: 65536 })));
  assert.throws(() => encodeMessage(input({ y: -1 })));
  assert.throws(() => encodeMessage(input({ x: 1.5 })));
  assert.throws(() => encodeMessage({ Input: { Wheel: { display_id: 1, horizontal: 32768, vertical: 0 } } }));
  assert.throws(() => encodeMessage({ SelectDisplay: { display_id: 2 ** 32 } }));
  assert.throws(() => encodeMessage({ SetQuality: { quality: { preset: "Perfect", bandwidth_limit_bits_per_second: null } } }));
  assert.throws(() => encodeMessage({ SetBitrate: { bits_per_second: 1 } }));
  // A transfer's id is a bigint of 64 bits; a size is a number that's exact.
  assert.throws(() => encodeMessage({ FileTransfer: { Ack: { id: 1 } } }));
  assert.throws(() => encodeMessage({ FileTransfer: { Ack: { id: 2n ** 64n } } }));
  assert.throws(() => encodeMessage({ FileTransfer: { Entry: { id: 1n, path: "a", size: 2 ** 53 } } }));
  assert.throws(() => encodeMessage({ ClipboardChunk: { offset: 0, total: 1, data: [1] } }));
  // A size the viewer can't count exactly is refused on the way in.
  assert.throws(() => decodeMessage(fromHex("1309ac02808080808080801000")));
});
