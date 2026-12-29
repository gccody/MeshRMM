// The canvas's mouse, wheel and keyboard events as the device's input. The
// canvas shows the video letterboxed in its box, so positions are mapped
// to the video; letterbox bars don't control the device, except to finish
// a drag. Keys go by their place on the keyboard, whatever its layout.
//
// Besides controlling the device, the pointer can draw annotations, or do
// nothing in a view-only session. A view-only session sends no keys,
// pastes or dropped files either, drawing or not. Pasting with the keyboard
// first puts what the technician pasted on the device's clipboard, then
// presses the device's own paste keys; input that follows waits for it, so
// it lands after the paste.
import { HeldInput, type Rect, WheelNormalizer, letterbox, normalize, normalizeClamped, pointerButton } from "./input.ts";
import { scanCode } from "./keymap.ts";
import type { Annotation, DevicePlatform, DisplayId, RemoteInput } from "./protocol.ts";

// What the pointer does.
export type PointerMode = "control" | "annotate" | "view";

export type InputTarget = {
  // The display the video shows, or null while there's none to control.
  displayId: () => DisplayId | null;
  // The video's size in pixels.
  videoSize: () => { width: number; height: number } | null;
  // The technician's input doesn't go to the device.
  viewOnly: () => boolean;
  // The pointer draws on the device's screen.
  annotating: () => boolean;
  platform: () => DevicePlatform | null;
  // Sends input: the person's, or the viewer's own (`automatic`), such as
  // letting go of keys when the page loses focus.
  send: (input: RemoteInput, automatic: boolean) => void;
  // A pointer move, which may be merged with the next.
  move: (displayId: DisplayId, x: number, y: number) => void;
  annotate: (annotation: Annotation) => void;
  // Whether pasting puts the technician's clipboard on the device first.
  takesPaste: () => boolean;
  // Sends what the technician pasted. Resolves true when the device should
  // paste it with its paste keys, false when it needs none, as for files.
  paste: (data: DataTransfer, displayId: DisplayId) => Promise<boolean>;
  // Files dropped on the video, at a point normalized like pointer input.
  drop: (data: DataTransfer, displayId: DisplayId, x: number, y: number) => void;
  dragging: (files: boolean) => void;
  // A click or key press, in which a browser lets the page write the
  // clipboard.
  gesture: () => void;
  // A key the viewer uses itself, such as the diagnostics shortcut; true
  // when it was one.
  shortcut: (code: string) => boolean;
};

// PointerEvent.buttons' bit for each PointerEvent.button.
const BUTTON_BITS = [1, 4, 2, 8, 16];

const CONTROL: readonly [number, boolean] = [0x1d, false];
const WINDOWS_KEY: readonly [number, boolean] = [0x5b, true];
const V = 0x2f;
// The paste waits this long for the browser's paste event, then the keys
// go as they are; later input waits at most this long for the paste.
const PASTE_EVENT_MS = 30;
const PASTE_HOLD_MS = 3_000;
// An annotation stroke is extended at most this often.
const ANNOTATE_INTERVAL_MS = 16;

// Shift, Ctrl, Alt, the Windows keys and Caps Lock, by scan code.
export const isModifier = (code: number, extended: boolean) =>
  code === 0x2a || code === 0x36 || code === 0x1d || code === 0x38 || code === 0x3a || (extended && (code === 0x5b || code === 0x5c));

// Whether Num Lock decides what a key does: the number pad's digits and its
// decimal point, by scan code.
export const followsNumLock = (code: number, extended: boolean) =>
  !extended && ((code >= 0x47 && code <= 0x49) || (code >= 0x4b && code <= 0x4d) || (code >= 0x4f && code <= 0x53));

const isMac = () => /Mac|iPhone|iPad/.test(navigator.platform);

// The technician's paste shortcut: Command+V on a Mac, else Ctrl+V or
// Shift+Insert.
export function isPasteShortcut(event: Pick<KeyboardEvent, "code" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey">, mac: boolean): boolean {
  if (event.altKey) return false;
  if (event.code === "KeyV") return mac ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey;
  return event.code === "Insert" && event.shiftKey && !event.ctrlKey && !event.metaKey;
}

// The device's paste keys with `held` keys down: the held modifiers are let
// go, Ctrl+V, or Command+V on a Mac, is pressed, and the modifiers pressed
// again.
export function pasteChord(displayId: DisplayId, platform: DevicePlatform | null, held: readonly (readonly [number, boolean])[]): RemoteInput[] {
  const key = ([scan_code, extended]: readonly [number, boolean], pressed: boolean): RemoteInput => ({ Key: { display_id: displayId, scan_code, extended, pressed } });
  // Caps Lock is a toggle, not held for a shortcut.
  const modifiers = held.filter(([code, extended]) => isModifier(code, extended) && code !== 0x3a);
  const chord = platform === "macos" ? WINDOWS_KEY : CONTROL;
  return [
    ...modifiers.map((modifier) => key(modifier, false)),
    key(chord, true),
    key([V, false], true),
    key([V, false], false),
    key(chord, false),
    ...modifiers.map((modifier) => key(modifier, true)),
  ];
}

// What the pointer does: it draws while annotating, view only or not, and
// otherwise controls the device unless the session is view only.
export const pointerMode = (viewOnly: boolean, annotating: boolean): PointerMode =>
  annotating ? "annotate" : viewOnly ? "view" : "control";

// Listens for input on `canvas` until the returned function is called.
export function attachInput(canvas: HTMLCanvasElement, target: InputTarget): () => void {
  const mode = () => pointerMode(target.viewOnly(), target.annotating());
  const held = new HeldInput();
  const wheel = new WheelNormalizer();
  // While a paste is on its way, the input after it, in order; a pointer
  // move replaces the one before it.
  let holding: (() => void)[] | null = null;
  let heldMove: (() => void) | null = null;
  let holdTimer: number | undefined;
  // The paste shortcut was pressed and its paste event hasn't come yet.
  let pastePending: { timer: number; send: () => void } | null = null;
  // Keys the viewer took for itself; their release isn't sent either.
  const shortcutKeys = new Set<string>();
  let stroke: { lastAt: number } | null = null;

  const run = (action: () => void, isMove = false) => {
    if (!holding) {
      action();
    } else if (isMove) {
      heldMove = action;
    } else {
      if (heldMove) holding.push(heldMove);
      heldMove = null;
      holding.push(action);
    }
  };

  const release = () => {
    const queued = holding ?? [];
    if (heldMove) queued.push(heldMove);
    holding = null;
    heldMove = null;
    window.clearTimeout(holdTimer);
    for (const action of queued) action();
  };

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

  // Lets go of everything held, as the page loses focus. A paste shortcut
  // whose paste event hasn't come is dropped, and the releases follow
  // whatever input waits for a paste, so they never reach the device
  // before the presses they let go of. Between connections there is no
  // display to send them to: the device let go when the connection ended,
  // and what is still down here must not be pressed there again.
  const releaseAll = () => {
    if (pastePending) {
      window.clearTimeout(pastePending.timer);
      pastePending = null;
    }
    const display = target.displayId();
    if (display === null) {
      held.forgetAll();
      return;
    }
    for (const input of held.releaseAll(display)) run(() => target.send(input, true));
  };

  const button = (event: PointerEvent, pressed: boolean) => {
    const display = target.displayId();
    const which = pointerButton(event.button);
    if (!which) return;
    if (display === null) {
      if (!pressed) held.forgetButton(which);
      return;
    }
    const input = held.button(display, position(event, false), which, pressed);
    if (!input) return;
    if (pressed) canvas.setPointerCapture(event.pointerId);
    run(() => target.send(input, false));
  };

  const annotateButton = (event: PointerEvent, pressed: boolean) => {
    const display = target.displayId();
    if (display === null) return;
    if (event.button === 2) {
      if (pressed) target.annotate("Clear");
      return;
    }
    if (event.button !== 0) return;
    if (!pressed) {
      stroke = null;
      return;
    }
    const point = position(event, false);
    if (!point) return;
    canvas.setPointerCapture(event.pointerId);
    stroke = { lastAt: event.timeStamp };
    target.annotate({ Start: { display_id: display, x: point[0], y: point[1] } });
  };

  const onPointerDown = (event: PointerEvent) => {
    canvas.focus({ preventScroll: true });
    event.preventDefault();
    target.gesture();
    const pointer = mode();
    if (pointer === "annotate") annotateButton(event, true);
    else if (pointer === "control") button(event, true);
  };
  // A button held when the mode changed is still let go.
  const releaseHeld = (event: PointerEvent) => {
    const which = pointerButton(event.button);
    if (which && held.holds(which)) button(event, false);
  };
  const onPointerUp = (event: PointerEvent) => {
    event.preventDefault();
    const pointer = mode();
    if (pointer === "control") button(event, false);
    else releaseHeld(event);
    if (pointer === "annotate") annotateButton(event, false);
  };
  const onPointerMove = (event: PointerEvent) => {
    const pointer = mode();
    const display = target.displayId();
    if (pointer === "annotate") {
      if (!stroke || display === null || event.timeStamp - stroke.lastAt < ANNOTATE_INTERVAL_MS) return;
      const point = position(event, true);
      if (!point) return;
      stroke.lastAt = event.timeStamp;
      target.annotate({ Extend: { display_id: display, x: point[0], y: point[1] } });
      return;
    }
    // A second button pressed or let go while one is held comes as a move.
    if (event.button >= 0 && event.button < BUTTON_BITS.length) {
      const pressed = (event.buttons & BUTTON_BITS[event.button]) !== 0;
      if (pointer === "control") button(event, pressed);
      else if (!pressed) releaseHeld(event);
      return;
    }
    if (pointer !== "control" || display === null) return;
    const point = position(event, held.dragging);
    if (point) run(() => target.move(display, point[0], point[1]), true);
  };
  const onWheel = (event: WheelEvent) => {
    // Also keeps Ctrl+wheel from zooming the page.
    event.preventDefault();
    if (mode() !== "control") return;
    const display = target.displayId();
    const point = position(event, false);
    if (display === null || !point) return;
    const [horizontal, vertical] = wheel.normalize(event.deltaX, event.deltaY, event.deltaMode);
    if (horizontal === 0 && vertical === 0) return;
    run(() => target.send({ WheelAt: { display_id: display, x: point[0], y: point[1], horizontal, vertical } }, false));
  };
  // The right button's menu, and the back and forward buttons' navigation,
  // belong to the device.
  const prevent = (event: Event) => event.preventDefault();
  const preventNavigation = (event: MouseEvent) => {
    if (event.button === 3 || event.button === 4) event.preventDefault();
  };

  const sendKey = (display: DisplayId, code: readonly [number, boolean], pressed: boolean, repeat: boolean) => {
    const input = held.key(display, code[0], code[1], pressed, repeat);
    if (input) run(() => target.send(input, false));
  };

  // The paste event didn't come: the keys go to the device as they are.
  const flushPaste = () => {
    const pending = pastePending;
    pastePending = null;
    if (!pending) return;
    window.clearTimeout(pending.timer);
    pending.send();
  };

  const onKey = (event: KeyboardEvent) => {
    if (event.isComposing) return;
    const pressed = event.type === "keydown";
    if (pressed) target.gesture();
    if (pressed && !event.repeat && target.shortcut(event.code)) {
      shortcutKeys.add(event.code);
      event.preventDefault();
      return;
    }
    if (!pressed && shortcutKeys.delete(event.code)) {
      event.preventDefault();
      return;
    }
    const code = scanCode(event.code);
    const display = target.displayId();
    if (code && display === null && !pressed) held.forgetKey(code[0], code[1]);
    if (!code || display === null || target.viewOnly()) return;
    if (!pressed && event.code === "KeyV") flushPaste();
    if (pressed && !event.repeat && isPasteShortcut(event, isMac()) && target.takesPaste()) {
      // Left to the browser, which pastes what it has into a paste event.
      flushPaste();
      pastePending = { timer: window.setTimeout(flushPaste, PASTE_EVENT_MS), send: () => sendKey(display, code, true, false) };
      return;
    }
    // The browser's own shortcuts, where it lets a page keep them.
    event.preventDefault();
    if (pressed && !event.repeat && followsNumLock(code[0], code[1])) {
      // A Mac's number pad always types digits.
      const on = isMac() || event.getModifierState("NumLock");
      run(() => target.send({ NumLock: { display_id: display, on } }, false));
    }
    sendKey(display, code, pressed, event.repeat);
    // A Mac doesn't report letting go of other keys while Command is down,
    // so they are let go with it.
    if (!pressed && (event.code === "MetaLeft" || event.code === "MetaRight") && isMac()) {
      for (const release of held.releaseKeys(display, (scan, extended) => !isModifier(scan, extended))) run(() => target.send(release, true));
    }
  };

  const onPaste = (event: ClipboardEvent) => {
    if (!pastePending || !event.clipboardData) return;
    event.preventDefault();
    window.clearTimeout(pastePending.timer);
    pastePending = null;
    const display = target.displayId();
    if (display === null) return;
    // The input after the paste waits for it.
    holding ??= [];
    window.clearTimeout(holdTimer);
    holdTimer = window.setTimeout(release, PASTE_HOLD_MS);
    void target.paste(event.clipboardData, display).then(
      (chord) => {
        if (chord && holding) {
          for (const input of pasteChord(display, target.platform(), held.keys)) target.send(input, true);
        }
        release();
      },
      () => release(),
    );
  };

  const onDragOver = (event: DragEvent) => {
    if (!event.dataTransfer?.types.includes("Files") || target.viewOnly()) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "copy";
    target.dragging(true);
  };
  const onDragLeave = () => target.dragging(false);
  const onDrop = (event: DragEvent) => {
    target.dragging(false);
    if (!event.dataTransfer?.types.includes("Files") || target.viewOnly()) return;
    event.preventDefault();
    const display = target.displayId();
    const point = position(event, true);
    if (display === null || !point) return;
    target.drop(event.dataTransfer, display, point[0], point[1]);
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
    [canvas, "dragover", onDragOver as EventListener],
    [canvas, "dragleave", onDragLeave],
    [canvas, "drop", onDrop as EventListener],
    [canvas, "blur", releaseAll],
    [document, "paste", onPaste as EventListener],
    [window, "blur", releaseAll],
    [document, "visibilitychange", onVisibility],
  ];
  for (const [element, type, listener, options] of listeners) element.addEventListener(type, listener, options);
  return () => {
    flushPaste();
    release();
    releaseAll();
    for (const [element, type, listener, options] of listeners) element.removeEventListener(type, listener, options);
  };
}
