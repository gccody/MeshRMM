// Small per-browser choices: the color theme, the sidebar's width and the
// sections it folds away, and how the Devices page lays out. They live in
// localStorage, which can be missing or refuse access (private windows,
// blocked site data), so every read falls back to the default and every
// write may quietly do nothing. No React or DOM types beyond Storage here,
// so node:test loads it directly.

export type ThemePreference = "system" | "light" | "dark";
export const THEME_PREFERENCES: readonly ThemePreference[] = ["system", "light", "dark"];

const KEY_PREFIX = "meshrmm.";

function storage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

export function readPreference(name: string): string | null {
  try {
    return storage()?.getItem(KEY_PREFIX + name) ?? null;
  } catch {
    return null;
  }
}

export function writePreference(name: string, value: string | null) {
  try {
    const store = storage();
    if (!store) return;
    if (value === null) store.removeItem(KEY_PREFIX + name);
    else store.setItem(KEY_PREFIX + name, value);
  } catch {
    // Storage refused: the choice lasts until the page closes.
  }
}

export const parseTheme = (value: string | null): ThemePreference =>
  THEME_PREFERENCES.includes(value as ThemePreference) ? value as ThemePreference : "system";

// "system" follows the operating system through the stylesheet's
// color-scheme; a chosen theme overrides it on the root element.
export function applyTheme(preference: ThemePreference, root: { dataset: DOMStringMap } | null = typeof document === "undefined" ? null : document.documentElement) {
  if (!root) return;
  if (preference === "system") delete root.dataset.theme;
  else root.dataset.theme = preference;
}

// A list of names kept as one comma-separated preference.
export const parseNames = (value: string | null): string[] => (value ?? "").split(",").filter(Boolean);
