// The canvas's mouse, wheel and keyboard events as the device's input. The
// canvas shows the video letterboxed in its box, so positions are mapped
// to the video; letterbox bars don't control the device, except to finish
// a drag. Keys go by their place on the keyboard, whatever its layout.
import { HeldInput, type Rect, WheelNormalizer, letterbox, normalize, normalizeClamped, pointerButton } from "./input.ts";
import { scanCode } from "./keymap.ts";
import type { DisplayId, RemoteInput } from "./protocol.ts";

export type InputTarget = {
  // The display the video shows, or null while there's none to control.
  displayId: () => DisplayId | null;
  // The video's size in pixels.
  videoSize: () => { width: number; height: number } | null;
  // Sends input: the person's, or the viewer's own (`automatic`), such as
  // letting go of keys when the page loses focus.
  send: (input: RemoteInput, automatic: boolean) => void;
  // A pointer move, which may be merged with the next.
  move: (displayId: DisplayId, x: number, y: number) => void;
};

// PointerEvent.buttons' bit for each PointerEvent.button.
const BUTTON_BITS = [1, 4, 2, 8, 16];

// Shift, Ctrl, Alt, the Windows keys and Caps Lock, by scan code.
const isModifier = (code: number, extended: boolean) =>
  code === 0x2a || code === 0x36 || code === 0x1d || code === 0x38 || code === 0x3a || (extended && (code === 0x5b || code === 0x5c));

const isMac = () => /Mac|iPhone|iPad/.test(navigator.platform);

// Listens for input on `canvas` until the returned function is called.
export function attachInput(canvas: HTMLCanvasElement, target: InputTarget): () => void {
  const held = new HeldInput();
  const wheel = new WheelNormalizer();

  const videoRect = (): Rect | null => {
    const size = target.videoSize();
    if (!size) return null;
    const box = canvas.getBoundingClientRect();
    return letterbox({ left: box.left, top: box.top, width: box.width, height: box.height }, size.width, size.height);
  };

  const position = (event: MouseEvent, clamped: boolean): [number, number] | null => {
    const video = videoRect();
    if (!video || video.width <= 0) return null;
    return clamped ? normalizeClamped(video, event.clientX, event.clientY) : normalize(video, event.clientX, event.clientY);
  };

  const releaseAll = () => {
    const display = target.displayId();
    if (display === null) return;
    for (const input of held.releaseAll(display)) target.send(input, true);
  };

  const button = (event: PointerEvent, pressed: boolean) => {
    const display = target.displayId();
    const which = pointerButton(event.button);
    if (display === null || !which) return;
    const input = held.button(display, position(event, false), which, pressed);
    if (!input) return;
    if (pressed) canvas.setPointerCapture(event.pointerId);
    target.send(input, false);
  };

  const onPointerDown = (event: PointerEvent) => {
    canvas.focus({ preventScroll: true });
    event.preventDefault();
    button(event, true);
  };
  const onPointerUp = (event: PointerEvent) => {
    event.preventDefault();
    button(event, false);
  };
  const onPointerMove = (event: PointerEvent) => {
    // A second button pressed or let go while one is held comes as a move.
    if (event.button >= 0 && event.button < BUTTON_BITS.length) {
      button(event, (event.buttons & BUTTON_BITS[event.button]) !== 0);
      return;
    }
    const display = target.displayId();
    if (display === null) return;
    const point = position(event, held.dragging);
    if (point) target.move(display, point[0], point[1]);
  };
  const onWheel = (event: WheelEvent) => {
    // Also keeps Ctrl+wheel from zooming the page.
    event.preventDefault();
    const display = target.displayId();
    const point = position(event, false);
    if (display === null || !point) return;
    const [horizontal, vertical] = wheel.normalize(event.deltaX, event.deltaY, event.deltaMode);
    if (horizontal === 0 && vertical === 0) return;
    target.send({ WheelAt: { display_id: display, x: point[0], y: point[1], horizontal, vertical } }, false);
  };
  // The right button's menu, and the back and forward buttons' navigation,
  // belong to the device.
  const prevent = (event: Event) => event.preventDefault();
  const preventNavigation = (event: MouseEvent) => {
    if (event.button === 3 || event.button === 4) event.preventDefault();
  };

  const onKey = (event: KeyboardEvent) => {
    if (event.isComposing) return;
    const code = scanCode(event.code);
    const display = target.displayId();
    if (!code || display === null) return;
    // The browser's own shortcuts, where it lets a page keep them.
    event.preventDefault();
    const pressed = event.type === "keydown";
    const input = held.key(display, code[0], code[1], pressed, event.repeat);
    if (input) target.send(input, false);
    // A Mac doesn't report letting go of other keys while Command is down,
    // so they are let go with it.
    if (!pressed && (event.code === "MetaLeft" || event.code === "MetaRight") && isMac()) {
      for (const release of held.releaseKeys(display, (scan, extended) => !isModifier(scan, extended))) target.send(release, true);
    }
  };
  const onVisibility = () => {
    if (document.visibilityState === "hidden") releaseAll();
  };

  const listeners: [EventTarget, string, EventListener, AddEventListenerOptions?][] = [
    [canvas, "pointerdown", onPointerDown as EventListener],
    [canvas, "pointerup", onPointerUp as EventListener],
    [canvas, "pointermove", onPointerMove as EventListener],
    [canvas, "pointercancel", releaseAll],
    [canvas, "wheel", onWheel as EventListener, { passive: false }],
    [canvas, "contextmenu", prevent],
    [canvas, "mousedown", preventNavigation as EventListener],
    [canvas, "mouseup", preventNavigation as EventListener],
    [canvas, "auxclick", preventNavigation as EventListener],
    [canvas, "keydown", onKey as EventListener],
    [canvas, "keyup", onKey as EventListener],
    [canvas, "blur", releaseAll],
    [window, "blur", releaseAll],
    [document, "visibilitychange", onVisibility],
  ];
  for (const [element, type, listener, options] of listeners) element.addEventListener(type, listener, options);
  return () => {
    releaseAll();
    for (const [element, type, listener, options] of listeners) element.removeEventListener(type, listener, options);
  };
}
