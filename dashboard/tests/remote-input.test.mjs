import assert from "node:assert/strict";
import test from "node:test";
import { HeldInput, KeysDown, WheelNormalizer, letterbox, normalize, normalizeClamped, pointerButton } from "../features/remote/input.ts";
import { KNOWN_CODES, scanCode } from "../features/remote/keymap.ts";

test("letters are the keys in the same place on a US keyboard", () => {
  assert.deepEqual(scanCode("KeyQ"), [0x10, false]);
  assert.deepEqual(scanCode("KeyP"), [0x19, false]);
  assert.deepEqual(scanCode("KeyA"), [0x1e, false]);
  assert.deepEqual(scanCode("KeyL"), [0x26, false]);
  assert.deepEqual(scanCode("KeyZ"), [0x2c, false]);
  assert.deepEqual(scanCode("KeyM"), [0x32, false]);
  assert.equal(KNOWN_CODES.filter((code) => /^Key[A-Z]$/.test(code)).length, 26);
});

test("digits, function keys and the keys between them have their set-1 codes", () => {
  assert.deepEqual(scanCode("Digit1"), [0x02, false]);
  assert.deepEqual(scanCode("Digit9"), [0x0a, false]);
  assert.deepEqual(scanCode("Digit0"), [0x0b, false]);
  assert.deepEqual(scanCode("F1"), [0x3b, false]);
  assert.deepEqual(scanCode("F10"), [0x44, false]);
  assert.deepEqual(scanCode("F11"), [0x57, false]);
  assert.deepEqual(scanCode("F12"), [0x58, false]);
  assert.deepEqual(scanCode("F13"), [0x64, false]);
  assert.deepEqual(scanCode("F23"), [0x6e, false]);
  assert.deepEqual(scanCode("F24"), [0x76, false]);
  assert.deepEqual(scanCode("Escape"), [0x01, false]);
  assert.deepEqual(scanCode("Backspace"), [0x0e, false]);
  assert.deepEqual(scanCode("Space"), [0x39, false]);
});

test("extended keys carry the E0 prefix their unextended twins don't", () => {
  assert.deepEqual(scanCode("Enter"), [0x1c, false]);
  assert.deepEqual(scanCode("NumpadEnter"), [0x1c, true]);
  assert.deepEqual(scanCode("ControlLeft"), [0x1d, false]);
  assert.deepEqual(scanCode("ControlRight"), [0x1d, true]);
  assert.deepEqual(scanCode("Numpad8"), [0x48, false]);
  assert.deepEqual(scanCode("ArrowUp"), [0x48, true]);
  assert.deepEqual(scanCode("Delete"), [0x53, true]);
  // Windows has Num Lock extended and Pause not.
  assert.deepEqual(scanCode("NumLock"), [0x45, true]);
  assert.deepEqual(scanCode("Pause"), [0x45, false]);
});

test("Command on a Mac, under either name, is the Windows key", () => {
  assert.deepEqual(scanCode("MetaLeft"), [0x5b, true]);
  assert.deepEqual(scanCode("MetaRight"), [0x5c, true]);
  assert.deepEqual(scanCode("OSLeft"), [0x5b, true]);
  assert.deepEqual(scanCode("OSRight"), [0x5c, true]);
});

test("each key has its own code, and a key Windows can't name has none", () => {
  const seen = new Map();
  for (const code of KNOWN_CODES) {
    if (code === "OSLeft" || code === "OSRight") continue;
    const key = scanCode(code).join();
    assert.ok(!seen.has(key), `${code} and ${seen.get(key)} share ${key}`);
    seen.set(key, code);
  }
  assert.equal(scanCode("Fn"), null);
  assert.equal(scanCode("Unidentified"), null);
  assert.equal(scanCode(""), null);
});

test("the video is letterboxed, centred, into the area", () => {
  const area = { left: 10, top: 20, width: 800, height: 800 };
  assert.deepEqual(letterbox(area, 1600, 900), { left: 10, top: 195, width: 800, height: 450 });
  assert.deepEqual(letterbox({ left: 0, top: 0, width: 400, height: 100 }, 100, 100), { left: 150, top: 0, width: 100, height: 100 });
  assert.deepEqual(letterbox(area, 0, 1080), { ...area, width: 0, height: 0 });
});

test("points in the video span the protocol's 0..=65535", () => {
  const video = { left: 100, top: 50, width: 200, height: 100 };
  assert.deepEqual(normalize(video, 100, 50), [0, 0]);
  assert.deepEqual(normalize(video, 200, 100), [32_768, 32_768]);
  assert.deepEqual(normalize(video, 299.999, 149.999), [65_535, 65_535]);
  // The letterbox bars don't control the device.
  assert.equal(normalize(video, 99, 60), null);
  assert.equal(normalize(video, 300, 60), null);
  assert.equal(normalize(video, 150, 150), null);
  // Clamping moves the point to the nearest edge instead.
  assert.deepEqual(normalizeClamped(video, 0, 1000), [0, 65_535]);
  assert.deepEqual(normalizeClamped(video, 1000, -5), [65_535, 0]);
});

test("the browser's buttons are the protocol's", () => {
  assert.equal(pointerButton(0), "Left");
  assert.equal(pointerButton(1), "Middle");
  assert.equal(pointerButton(2), "Right");
  assert.equal(pointerButton(3), "Back");
  assert.equal(pointerButton(4), "Forward");
  assert.equal(pointerButton(5), null);
  assert.equal(pointerButton(-1), null);
});

test("a wheel notch is 120 units, scrolling down negative", () => {
  const wheel = new WheelNormalizer();
  // Lines: Firefox's notch is three.
  assert.deepEqual(wheel.normalize(0, 3, 1), [0, -120]);
  assert.deepEqual(wheel.normalize(0, -3, 1), [0, 120]);
  assert.deepEqual(wheel.normalize(3, 0, 1), [120, 0]);
  // A page is a notch.
  assert.deepEqual(wheel.normalize(0, 1, 2), [0, -120]);
  // Pixels: Chromium's notch is 100.
  assert.deepEqual(wheel.normalize(0, 100, 0), [0, -120]);
  assert.deepEqual(wheel.normalize(-100, 0, 0), [-120, 0]);
});

test("fine scrolling adds up in eighths of a notch", () => {
  const wheel = new WheelNormalizer();
  // Under an eighth of a notch scrolls nothing yet.
  assert.deepEqual(wheel.normalize(0, 10, 0), [0, 0]);
  // 20 pixels in all is 1.6 eighths: one now, the rest kept.
  assert.deepEqual(wheel.normalize(0, 10, 0), [0, -15]);
  assert.deepEqual(wheel.normalize(0, 5, 0), [0, -15]);
  // Turning back drops what was kept in the other direction.
  assert.deepEqual(wheel.normalize(0, -10, 0), [0, 0]);
  assert.deepEqual(wheel.normalize(0, -5, 0), [0, 15]);
  // The axes add up separately.
  assert.deepEqual(wheel.normalize(25, 0, 0), [30, 0]);
});

test("huge wheel deltas are clamped to the protocol's range", () => {
  const wheel = new WheelNormalizer();
  assert.deepEqual(wheel.normalize(0, 1e6, 1), [0, -32_768]);
  assert.deepEqual(wheel.normalize(0, -1e6, 1), [0, 32_767]);
});

test("only a fresh press holds a key, and only a held key is released", () => {
  const held = new HeldInput();
  // A repeat of a key pressed before the page had focus isn't sent.
  assert.equal(held.key(1, 0x1e, false, true, true), null);
  // Nor is the release of a key the device doesn't hold.
  assert.equal(held.key(1, 0x1e, false, false, false), null);
  assert.deepEqual(held.key(1, 0x1e, false, true, false), { Key: { display_id: 1, scan_code: 0x1e, extended: false, pressed: true } });
  assert.deepEqual(held.key(1, 0x1e, false, true, true), { Key: { display_id: 1, scan_code: 0x1e, extended: false, pressed: true } });
  // The extended twin is another key.
  assert.equal(held.key(1, 0x1e, true, false, false), null);
  assert.deepEqual(held.key(1, 0x1e, false, false, false), { Key: { display_id: 1, scan_code: 0x1e, extended: false, pressed: false } });
  assert.equal(held.key(1, 0x1e, false, false, false), null);
});

test("the viewer says keys are down until the last is up, and never for modifiers", () => {
  const down = new KeysDown();
  const key = (scan_code, pressed, extended = false) => down.note({ Key: { display_id: 1, scan_code, extended, pressed } });
  // Shift, Caps Lock, Num Lock and the Windows key.
  key(0x2a, true);
  key(0x3a, true);
  key(0x45, true);
  key(0x5b, true, true);
  down.note({ PointerMove: { display_id: 1, x: 1, y: 1 } });
  assert.equal(down.any, false);
  // 8 on the number pad and the up arrow share a scan code.
  key(0x48, true);
  key(0x48, true);
  key(0x48, true, true);
  key(0x48, false);
  assert.equal(down.any, true);
  key(0x48, false, true);
  assert.equal(down.any, false);
});

test("buttons press on the video and release anywhere", () => {
  const held = new HeldInput();
  assert.equal(held.button(1, null, "Left", true), null);
  assert.equal(held.dragging, false);
  assert.deepEqual(held.button(1, [10, 20], "Left", true), { PointerButtonAt: { display_id: 1, x: 10, y: 20, button: "Left", pressed: true } });
  assert.equal(held.dragging, true);
  // A drag that leaves the video still ends, where the pointer last was.
  assert.deepEqual(held.button(1, null, "Left", false), { PointerButton: { display_id: 1, button: "Left", pressed: false } });
  assert.equal(held.dragging, false);
  assert.equal(held.button(1, null, "Left", false), null);
  assert.deepEqual(held.button(1, [5, 5], "Right", false), { PointerButtonAt: { display_id: 1, x: 5, y: 5, button: "Right", pressed: false } });
});

test("releasing lets go of the held keys and buttons once", () => {
  const held = new HeldInput();
  held.key(1, 0x5b, true, true, false);
  held.key(1, 0x2e, false, true, false);
  held.key(1, 0x1d, false, true, false);
  held.button(1, [0, 0], "Left", true);
  // Releasing Command on a Mac lets go of the keys it hid the release of.
  const modifiers = new Set(["91,true", "29,false"]);
  assert.deepEqual(held.releaseKeys(1, (code, extended) => !modifiers.has(`${code},${extended}`)), [
    { Key: { display_id: 1, scan_code: 0x2e, extended: false, pressed: false } },
  ]);
  assert.deepEqual(held.releaseAll(2), [
    { Key: { display_id: 2, scan_code: 0x5b, extended: true, pressed: false } },
    { Key: { display_id: 2, scan_code: 0x1d, extended: false, pressed: false } },
    { PointerButton: { display_id: 2, button: "Left", pressed: false } },
  ]);
  assert.deepEqual(held.releaseAll(2), []);
  assert.equal(held.dragging, false);
});
