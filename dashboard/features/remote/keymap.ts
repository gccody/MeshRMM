// Physical keys, as a browser names them in KeyboardEvent.code, to the
// Windows set-1 scan codes viewers send, with whether each has the E0
// prefix. It matches the Linux viewer's table (remote/src/platform/linux/
// keymap.rs), so a key is the one in the same place on the device whatever
// the layout. Command on a Mac keyboard is the Windows key.

export type ScanCode = readonly [code: number, extended: boolean];

const plain = (code: number): ScanCode => [code, false];
const extended = (code: number): ScanCode => [code, true];

// The letter rows in scan-code order from Q, 0x10, so that A is 0x1e and Z
// 0x2c; each space is a punctuation or modifier key between the rows.
const LETTERS = `QWERTYUIOP${" ".repeat(4)}ASDFGHJKL${" ".repeat(5)}ZXCVBNM`;

function table(): Map<string, ScanCode> {
  const keys = new Map<string, ScanCode>();
  [...LETTERS].forEach((letter, index) => {
    if (letter !== " ") keys.set(`Key${letter}`, plain(0x10 + index));
  });
  for (let digit = 1; digit <= 9; digit += 1) keys.set(`Digit${digit}`, plain(0x01 + digit));
  keys.set("Digit0", plain(0x0b));
  for (let key = 1; key <= 10; key += 1) keys.set(`F${key}`, plain(0x3a + key));
  keys.set("F11", plain(0x57));
  keys.set("F12", plain(0x58));
  for (let key = 13; key <= 23; key += 1) keys.set(`F${key}`, plain(0x64 + key - 13));
  keys.set("F24", plain(0x76));
  const entries: [string, ScanCode][] = [
    ["Escape", plain(0x01)],
    ["Minus", plain(0x0c)],
    ["Equal", plain(0x0d)],
    ["Backspace", plain(0x0e)],
    ["Tab", plain(0x0f)],
    ["BracketLeft", plain(0x1a)],
    ["BracketRight", plain(0x1b)],
    ["Enter", plain(0x1c)],
    ["ControlLeft", plain(0x1d)],
    ["Semicolon", plain(0x27)],
    ["Quote", plain(0x28)],
    ["Backquote", plain(0x29)],
    ["ShiftLeft", plain(0x2a)],
    ["Backslash", plain(0x2b)],
    ["Comma", plain(0x33)],
    ["Period", plain(0x34)],
    ["Slash", plain(0x35)],
    ["ShiftRight", plain(0x36)],
    ["NumpadMultiply", plain(0x37)],
    ["AltLeft", plain(0x38)],
    ["Space", plain(0x39)],
    ["CapsLock", plain(0x3a)],
    // Windows reports Num Lock as extended, and Pause as its code without.
    ["NumLock", extended(0x45)],
    ["Pause", plain(0x45)],
    ["ScrollLock", plain(0x46)],
    ["Numpad7", plain(0x47)],
    ["Numpad8", plain(0x48)],
    ["Numpad9", plain(0x49)],
    ["NumpadSubtract", plain(0x4a)],
    ["Numpad4", plain(0x4b)],
    ["Numpad5", plain(0x4c)],
    ["Numpad6", plain(0x4d)],
    ["NumpadAdd", plain(0x4e)],
    ["Numpad1", plain(0x4f)],
    ["Numpad2", plain(0x50)],
    ["Numpad3", plain(0x51)],
    ["Numpad0", plain(0x52)],
    ["NumpadDecimal", plain(0x53)],
    ["IntlBackslash", plain(0x56)],
    ["NumpadEqual", plain(0x59)],
    ["KanaMode", plain(0x70)],
    ["IntlRo", plain(0x73)],
    ["Convert", plain(0x79)],
    ["NonConvert", plain(0x7b)],
    ["IntlYen", plain(0x7d)],
    ["NumpadComma", plain(0x7e)],
    ["Lang2", plain(0xf1)],
    ["Lang1", plain(0xf2)],
    ["MediaTrackPrevious", extended(0x10)],
    ["MediaTrackNext", extended(0x19)],
    ["NumpadEnter", extended(0x1c)],
    ["ControlRight", extended(0x1d)],
    ["AudioVolumeMute", extended(0x20)],
    ["LaunchApp2", extended(0x21)],
    ["MediaPlayPause", extended(0x22)],
    ["MediaStop", extended(0x24)],
    ["AudioVolumeDown", extended(0x2e)],
    ["AudioVolumeUp", extended(0x30)],
    ["BrowserHome", extended(0x32)],
    ["NumpadDivide", extended(0x35)],
    ["PrintScreen", extended(0x37)],
    ["AltRight", extended(0x38)],
    ["Home", extended(0x47)],
    ["ArrowUp", extended(0x48)],
    ["PageUp", extended(0x49)],
    ["ArrowLeft", extended(0x4b)],
    ["ArrowRight", extended(0x4d)],
    ["End", extended(0x4f)],
    ["ArrowDown", extended(0x50)],
    ["PageDown", extended(0x51)],
    ["Insert", extended(0x52)],
    ["Delete", extended(0x53)],
    ["MetaLeft", extended(0x5b)],
    ["MetaRight", extended(0x5c)],
    // Firefox before 118.
    ["OSLeft", extended(0x5b)],
    ["OSRight", extended(0x5c)],
    ["ContextMenu", extended(0x5d)],
    ["Power", extended(0x5e)],
    ["Sleep", extended(0x5f)],
    ["WakeUp", extended(0x63)],
    ["BrowserSearch", extended(0x65)],
    ["BrowserFavorites", extended(0x66)],
    ["BrowserRefresh", extended(0x67)],
    ["BrowserStop", extended(0x68)],
    ["BrowserForward", extended(0x69)],
    ["BrowserBack", extended(0x6a)],
    ["LaunchApp1", extended(0x6b)],
    ["LaunchMail", extended(0x6c)],
    ["MediaSelect", extended(0x6d)],
  ];
  for (const [code, scanCode] of entries) keys.set(code, scanCode);
  return keys;
}

const KEYS = table();

// The scan code of a KeyboardEvent.code, or null for a key Windows has no
// code for.
export function scanCode(code: string): ScanCode | null {
  return KEYS.get(code) ?? null;
}

// Every key the table knows, for tests.
export const KNOWN_CODES: readonly string[] = [...KEYS.keys()];
