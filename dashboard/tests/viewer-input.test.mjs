import assert from "node:assert/strict";
import test from "node:test";
import { attachInput, pointerMode } from "../features/remote/viewer-input.ts";

// The page around the canvas, as far as the viewer's input listens to it.
globalThis.window = Object.assign(new EventTarget(), { setTimeout, clearTimeout });
globalThis.document = Object.assign(new EventTarget(), { visibilityState: "visible" });

class FakeCanvas extends EventTarget {
  focus() {}
  setPointerCapture() {}
  getBoundingClientRect() {
    return { left: 0, top: 0, width: 1000, height: 500 };
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// An event of `type` with `fields`, `timeStamp` included.
function event(type, fields = {}) {
  const { timeStamp, ...rest } = fields;
  const made = Object.assign(new Event(type), rest);
  if (timeStamp !== undefined) Object.defineProperty(made, "timeStamp", { value: timeStamp });
  return made;
}

// Input attached to a canvas showing display 1, recording what it sends.
function attached(overrides = {}) {
  const canvas = new FakeCanvas();
  const state = { viewOnly: false, annotating: false };
  const sent = [];
  const annotations = [];
  const drops = [];
  const detach = attachInput(canvas, {
    displayId: () => 1,
    videoSize: () => ({ width: 1000, height: 500 }),
    viewOnly: () => state.viewOnly,
    annotating: () => state.annotating,
    platform: () => "windows",
    send: (input) => sent.push(input),
    move: (display_id, x, y) => sent.push({ PointerMove: { display_id, x, y } }),
    annotate: (annotation) => annotations.push(annotation),
    takesPaste: () => true,
    paste: () => Promise.resolve(true),
    drop: (_data, displayId, x, y) => drops.push([displayId, x, y]),
    dragging: () => {},
    gesture: () => {},
    shortcut: () => false,
    ...overrides,
  });
  return {
    canvas,
    state,
    sent,
    annotations,
    drops,
    detach,
    key: (type, code, fields = {}) => canvas.dispatchEvent(event(type, { code, ...fields })),
    pointer: (type, fields) => canvas.dispatchEvent(event(type, { pointerId: 1, ...fields })),
    // Keys as the device sees them: scan code in hex, + pressed or - let go.
    keys: () => sent.filter((input) => "Key" in input).map(({ Key }) => `${Key.scan_code.toString(16)}${Key.pressed ? "+" : "-"}`),
  };
}

test("the pointer draws while annotating, view only or not; otherwise view only keeps it off the device", () => {
  assert.equal(pointerMode(false, false), "control");
  assert.equal(pointerMode(true, false), "view");
  assert.equal(pointerMode(false, true), "annotate");
  assert.equal(pointerMode(true, true), "annotate");
});

test("a view-only session sends no keys, pastes or dropped files, whichever was turned on first", () => {
  for (const order of [["viewOnly", "annotating"], ["annotating", "viewOnly"]]) {
    const input = attached();
    for (const toggle of order) {
      input.state[toggle] = true;
      input.key("keydown", "KeyA");
      input.key("keyup", "KeyA");
    }
    const sentWhileAnnotatingFirst = input.keys();
    input.key("keydown", "ControlLeft", { ctrlKey: true });
    input.key("keydown", "KeyV", { ctrlKey: true });
    document.dispatchEvent(event("paste", { clipboardData: {} }));
    input.canvas.dispatchEvent(event("drop", { dataTransfer: { types: ["Files"] }, clientX: 500, clientY: 250 }));
    input.canvas.dispatchEvent(event("wheel", { deltaX: 0, deltaY: 100, deltaMode: 0, clientX: 500, clientY: 250 }));
    // Only annotating, before view only came on, the keyboard still worked.
    assert.deepEqual(input.keys(), sentWhileAnnotatingFirst, order.join(" then "));
    assert.deepEqual(sentWhileAnnotatingFirst, order[0] === "annotating" ? ["1e+", "1e-"] : [], order.join(" then "));
    assert.deepEqual(input.drops, [], order.join(" then "));

    // The pointer still draws, and nothing reaches the device.
    const before = input.sent.length;
    input.pointer("pointerdown", { button: 0, buttons: 1, clientX: 100, clientY: 100, timeStamp: 0 });
    input.pointer("pointermove", { button: -1, buttons: 1, clientX: 200, clientY: 100, timeStamp: 50 });
    input.pointer("pointerup", { button: 0, buttons: 0, clientX: 200, clientY: 100, timeStamp: 60 });
    assert.deepEqual(input.annotations.map((annotation) => Object.keys(annotation)[0]), ["Start", "Extend"], order.join(" then "));
    assert.equal(input.sent.length, before);
    input.detach();
  }

  // Without view only, the same keys and drops go.
  const input = attached();
  input.key("keydown", "KeyA");
  input.key("keyup", "KeyA");
  input.canvas.dispatchEvent(event("drop", { dataTransfer: { types: ["Files"] }, clientX: 500, clientY: 250 }));
  assert.deepEqual(input.keys(), ["1e+", "1e-"]);
  assert.equal(input.drops.length, 1);
  input.detach();
});

test("a number-pad press says whether Num Lock is on", () => {
  const input = attached();
  const press = (code, on, fields = {}) => {
    input.sent.length = 0;
    input.key("keydown", code, { getModifierState: (name) => name === "NumLock" && on, ...fields });
    const sent = input.sent.map((message) => (message.NumLock ? message.NumLock.on : message.Key.scan_code));
    input.key("keyup", code);
    return sent;
  };
  assert.deepEqual(press("Numpad7", true), [true, 0x47]);
  assert.deepEqual(press("Numpad7", false), [false, 0x47]);
  assert.deepEqual(press("NumpadDecimal", true), [true, 0x53]);
  // Keys that Num Lock doesn't change.
  for (const [code, scan] of [["Home", 0x47], ["NumpadAdd", 0x4e], ["NumpadSubtract", 0x4a], ["Digit7", 8]]) {
    assert.deepEqual(press(code, true), [scan], code);
  }
  // Said once for a held key.
  input.key("keydown", "Numpad7", { getModifierState: () => true });
  input.sent.length = 0;
  input.key("keydown", "Numpad7", { getModifierState: () => true, repeat: true });
  assert.equal(input.sent.filter((message) => "NumLock" in message).length, 0);
  input.detach();
});

test("letting go as the page loses focus waits for input held behind a paste", async () => {
  let finish;
  const input = attached({ paste: () => new Promise((resolve) => (finish = resolve)) });
  input.key("keydown", "ControlLeft", { ctrlKey: true });
  input.key("keydown", "KeyV", { ctrlKey: true });
  document.dispatchEvent(event("paste", { clipboardData: {} }));
  input.key("keyup", "KeyV", { ctrlKey: true });
  input.key("keyup", "ControlLeft");
  // Pressed while the paste is on its way, so it waits for it.
  input.key("keydown", "KeyA");
  input.canvas.dispatchEvent(event("blur"));
  finish(true);
  await sleep(0);
  const keys = input.keys();
  assert.deepEqual(keys.filter((key) => key.startsWith("1e")), ["1e+", "1e-"], keys.join(" "));
  // As the device keeps them: nothing is left down.
  const down = new Set();
  for (const key of keys) {
    if (key.endsWith("+")) down.add(key.slice(0, -1));
    else down.delete(key.slice(0, -1));
  }
  assert.deepEqual([...down], [], keys.join(" "));
  input.detach();
});

test("a paste shortcut cut off by losing focus presses nothing more", async () => {
  const input = attached();
  input.key("keydown", "ControlLeft", { ctrlKey: true });
  input.key("keydown", "KeyV", { ctrlKey: true });
  input.canvas.dispatchEvent(event("blur"));
  // Past the wait for the paste event, after which the keys would go as
  // they are.
  await sleep(60);
  assert.deepEqual(input.keys(), ["1d+", "1d-"]);
  input.detach();
  assert.deepEqual(input.keys(), ["1d+", "1d-"]);
});

test("a key let go of between connections isn't pressed again by a paste", async () => {
  for (const letGo of [
    // The page lost focus, so the key's release never comes.
    () => window.dispatchEvent(event("blur")),
    // Or it came while there was no display to send it to.
    ({ key }) => key("keyup", "ShiftLeft"),
  ]) {
    let display = 1;
    const input = attached({ displayId: () => display });
    input.key("keydown", "ShiftLeft");
    assert.deepEqual(input.keys(), ["2a+"]);
    display = null;
    letGo(input);
    display = 1;
    input.sent.length = 0;
    input.key("keydown", "KeyV", { ctrlKey: true, metaKey: /Mac/.test(navigator.platform) });
    document.dispatchEvent(event("paste", { clipboardData: {} }));
    await sleep(5);
    assert.deepEqual(input.keys(), ["1d+", "2f+", "2f-", "1d-"]);
    input.detach();
  }
});

test("a button let go of between connections isn't held after", () => {
  let display = 1;
  const input = attached({ displayId: () => display });
  input.pointer("pointerdown", { button: 0, clientX: 500, clientY: 250 });
  display = null;
  input.pointer("pointerup", { button: 0, clientX: 500, clientY: 250 });
  display = 1;
  input.sent.length = 0;
  input.detach();
  assert.deepEqual(input.sent, []);
});
