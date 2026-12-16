import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { decodeMessage, encodeMessage } from "../features/remote/protocol.ts";

// The fixture the Rust protocol crate checks too
// (agent/protocol/tests/web_viewer.rs): each message as serde_json writes
// it, and its postcard bytes.
const FIXTURE = new URL("../../agent/protocol/tests/fixtures/web-viewer-messages.json", import.meta.url);
const entries = JSON.parse(readFileSync(FIXTURE, "utf8"));

const hex = (bytes) => Buffer.from(bytes).toString("hex");
const fromHex = (text) => Uint8Array.from(Buffer.from(text, "hex"));
const kind = (message) => (typeof message === "string" ? message : Object.keys(message)[0]);

test("the browser viewer writes each message as the Agent reads it", () => {
  for (const { message, postcard } of entries) {
    assert.equal(hex(encodeMessage(message)), postcard, JSON.stringify(message));
  }
});

test("the browser viewer reads each message as the Agent writes it", () => {
  for (const { message, postcard } of entries) {
    assert.deepEqual(decodeMessage(fromHex(postcard)), message);
  }
});

test("the fixture has every kind of message the browser viewer handles", () => {
  const covered = new Set(entries.map(({ message }) => kind(message)));
  for (const name of [
    "DeviceState", "DisplayConfiguration", "DisplayCatalog", "CursorShape", "MaintenanceState", "MaintenanceError", "Typing", "Stop",
    "ViewerCapabilities", "SetAudio", "RequestKeyframe", "SelectDisplay", "Input", "StopTyping", "SetQuality", "SendSecureAttention",
    "SetVideoPaused", "SetPreventIdleLock", "SetSessionCloseAction", "SetClearClipboardOnClose", "SetDisplayBorder",
    "SetWallpaperHidden", "SetRecording", "SetCursorCapture", "SetHeadlessResolution",
  ]) {
    assert.ok(covered.has(name), name);
  }
  const inputs = new Set(entries.filter(({ message }) => kind(message) === "Input").map(({ message }) => kind(message.Input)));
  assert.deepEqual([...inputs].sort(), ["Key", "PointerButton", "PointerButtonAt", "PointerMove", "TypeText", "Wheel", "WheelAt"]);
});

test("messages the browser viewer doesn't handle are skipped", () => {
  // ChatAvailable (18), ServiceChannelReady (26), and a kind newer than this
  // viewer (200, a two-byte index).
  assert.equal(decodeMessage(Uint8Array.of(18)), null);
  assert.equal(decodeMessage(Uint8Array.of(26)), null);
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
  assert.throws(() => encodeMessage({ SetQuality: { preset: "Perfect" } }));
  assert.throws(() => encodeMessage({ Chat: { text: "hi" } }));
});
