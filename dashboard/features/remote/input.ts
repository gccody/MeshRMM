// The browser viewer's mouse and keyboard, as the protocol carries them:
// pointer positions relative to the streamed display, wheel steps in
// Windows units, and the keys and buttons held down on the device so that
// losing focus can let them all go. Ports of the native viewer's
// video_layout.rs, wheel.rs and input.rs.
import type { DisplayId, PointerButton, RemoteInput } from "./protocol.ts";

export type Rect = { left: number; top: number; width: number; height: number };

// Where a video of `videoWidth` × `videoHeight` appears in `area`: as large
// as fits, centred, keeping its shape.
export function letterbox(area: Rect, videoWidth: number, videoHeight: number): Rect {
  if (videoWidth <= 0 || videoHeight <= 0 || area.width <= 0 || area.height <= 0) return { ...area, width: 0, height: 0 };
  const scale = Math.min(area.width / videoWidth, area.height / videoHeight);
  const width = videoWidth * scale;
  const height = videoHeight * scale;
  return { left: area.left + (area.width - width) / 2, top: area.top + (area.height - height) / 2, width, height };
}

// A point in `video`, in the protocol's 0..=65535 range across the display;
// a point outside it is moved to its nearest edge.
export function normalizeClamped(video: Rect, x: number, y: number): [number, number] {
  const axis = (position: number, start: number, length: number) => {
    const offset = Math.min(Math.max(position - start, 0), Math.max(length, 1));
    return Math.min(Math.floor((offset / Math.max(length, 1)) * 65_536), 65_535);
  };
  return [axis(x, video.left, video.width), axis(y, video.top, video.height)];
}

// Like normalizeClamped, but null for a point outside the video: letterbox
// bars don't control the device.
export function normalize(video: Rect, x: number, y: number): [number, number] | null {
  if (x < video.left || x >= video.left + video.width || y < video.top || y >= video.top + video.height) return null;
  return normalizeClamped(video, x, y);
}

// MouseEvent.button to the protocol's buttons.
export function pointerButton(button: number): PointerButton | null {
  return (["Left", "Middle", "Right", "Back", "Forward"] as const)[button] ?? null;
}

const WHEEL_DELTA = 120;
// A browser's wheel notch: 100 pixels in Chromium, 3 lines in Firefox.
const PIXELS_PER_NOTCH = 100;
const LINES_PER_NOTCH = 3;
// Fine scrolling goes in eighths of a notch, so a trackpad scrolls smoothly
// without every small movement scrolling a whole notch.
const STEPS_PER_NOTCH = 8;

// Wheel units in the protocol's i16, with no scrolling (0, -0 or NaN) as 0.
const clampWheel = (delta: number) => Math.min(Math.max(Math.round(delta) || 0, -32_768), 32_767);

// WheelEvent deltas, which count down and right as positive, to Windows
// wheel units, which count up and right.
export class WheelNormalizer {
  #horizontal = 0;
  #vertical = 0;

  normalize(deltaX: number, deltaY: number, deltaMode: number): [horizontal: number, vertical: number] {
    if (deltaMode === 0) {
      return [this.#precise(deltaX / PIXELS_PER_NOTCH, "horizontal"), this.#precise(-deltaY / PIXELS_PER_NOTCH, "vertical")];
    }
    this.#horizontal = 0;
    this.#vertical = 0;
    // Lines, or else pages, one notch each.
    const notches = deltaMode === 1 ? 1 / LINES_PER_NOTCH : 1;
    return [clampWheel(deltaX * notches * WHEEL_DELTA), clampWheel(-deltaY * notches * WHEEL_DELTA)];
  }

  #precise(notches: number, axis: "horizontal" | "vertical") {
    if (!Number.isFinite(notches) || notches === 0) return 0;
    let remainder = axis === "horizontal" ? this.#horizontal : this.#vertical;
    if (remainder !== 0 && Math.sign(remainder) !== Math.sign(notches)) remainder = 0;
    remainder += notches * STEPS_PER_NOTCH;
    const steps = Math.trunc(remainder);
    remainder -= steps;
    if (axis === "horizontal") this.#horizontal = remainder;
    else this.#vertical = remainder;
    return clampWheel((steps * WHEEL_DELTA) / STEPS_PER_NOTCH);
  }
}

// Shift, Ctrl, Alt, the Windows keys and Caps Lock, by scan code.
export const isModifier = (code: number, extended: boolean) =>
  code === 0x2a || code === 0x36 || code === 0x1d || code === 0x38 || code === 0x3a || (extended && (code === 0x5b || code === 0x5c));

const NUM_LOCK = 0x45;
const SCROLL_LOCK = 0x46;

// The keys sent down to the device and not yet up, other than modifiers and
// lock keys, which type nothing by themselves. While there are any the
// viewer keeps saying so (`KeysHeld`): a Linux device lets them go when it
// stops hearing it, before its desktop repeats them.
export class KeysDown {
  #keys = new Set<number>();

  note(input: RemoteInput) {
    if (!("Key" in input)) return;
    const { scan_code: code, extended, pressed } = input.Key;
    if (isModifier(code, extended) || code === NUM_LOCK || code === SCROLL_LOCK) return;
    const key = extended ? code | 0x1_0000 : code;
    if (pressed) this.#keys.add(key);
    else this.#keys.delete(key);
  }

  get any() {
    return this.#keys.size > 0;
  }
}

// The keys and buttons held down on the device.
export class HeldInput {
  #keys: (readonly [number, boolean])[] = [];
  #buttons: PointerButton[] = [];

  // The event for a key the browser reports, if any. Only a fresh press
  // holds a key: an auto-repeat of a key the device doesn't hold, such as
  // one already down when the page took focus, isn't sent, and nor is the
  // release of a key it doesn't hold.
  key(displayId: DisplayId, scanCode: number, extended: boolean, pressed: boolean, repeat: boolean): RemoteInput | null {
    const index = this.#keys.findIndex(([code, prefixed]) => code === scanCode && prefixed === extended);
    const held = index >= 0;
    if ((pressed && repeat && !held) || (!pressed && !held)) return null;
    if (!pressed) this.#keys.splice(index, 1);
    else if (!held) this.#keys.push([scanCode, extended]);
    return { Key: { display_id: displayId, scan_code: scanCode, extended, pressed } };
  }

  // The event for a button at `position` in the video, or null outside it.
  // A press outside is ignored; a release there still ends a drag that
  // began on the video, without moving the device's pointer to the edge.
  button(displayId: DisplayId, position: [number, number] | null, button: PointerButton, pressed: boolean): RemoteInput | null {
    const held = this.#buttons.includes(button);
    let input: RemoteInput;
    if (position) {
      input = { PointerButtonAt: { display_id: displayId, x: position[0], y: position[1], button, pressed } };
    } else if (!pressed && held) {
      input = { PointerButton: { display_id: displayId, button, pressed: false } };
    } else {
      return null;
    }
    if (!pressed) this.#buttons = this.#buttons.filter((other) => other !== button);
    else if (!held) this.#buttons.push(button);
    return input;
  }

  get dragging() {
    return this.#buttons.length > 0;
  }

  holds(button: PointerButton) {
    return this.#buttons.includes(button);
  }

  // The keys held down on the device, in the order they were pressed.
  get keys(): readonly (readonly [number, boolean])[] {
    return this.#keys;
  }

  // Forgets a key let go of where the device can't be told.
  forgetKey(scanCode: number, extended: boolean) {
    this.#keys = this.#keys.filter(([code, prefixed]) => code !== scanCode || prefixed !== extended);
  }

  forgetButton(button: PointerButton) {
    this.#buttons = this.#buttons.filter((other) => other !== button);
  }

  forgetAll() {
    this.#keys = [];
    this.#buttons = [];
  }

  // Releases the held keys `which` picks, and forgets them.
  releaseKeys(displayId: DisplayId, which: (scanCode: number, extended: boolean) => boolean): RemoteInput[] {
    const released = this.#keys.filter(([scanCode, extended]) => which(scanCode, extended));
    this.#keys = this.#keys.filter((key) => !released.includes(key));
    return released.map(([scanCode, extended]) => ({ Key: { display_id: displayId, scan_code: scanCode, extended, pressed: false } }));
  }

  // Releases every held key, then every held button, and forgets them.
  releaseAll(displayId: DisplayId): RemoteInput[] {
    const released: RemoteInput[] = [
      ...this.#keys.map(([scanCode, extended]): RemoteInput => ({ Key: { display_id: displayId, scan_code: scanCode, extended, pressed: false } })),
      ...this.#buttons.map((button): RemoteInput => ({ PointerButton: { display_id: displayId, button, pressed: false } })),
    ];
    this.forgetAll();
    return released;
  }
}
