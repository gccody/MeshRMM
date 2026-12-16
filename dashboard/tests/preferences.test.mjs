import assert from "node:assert/strict";
import test from "node:test";
import { applyTheme, parseNames, parseTheme, readPreference, writePreference } from "../lib/preferences.ts";

test("reads a theme, or follows the system for anything else", () => {
  assert.equal(parseTheme("dark"), "dark");
  assert.equal(parseTheme("light"), "light");
  for (const value of [null, "", "system", "Dark", "blue"]) assert.equal(parseTheme(value), "system", String(value));
});

test("a chosen theme marks the root element; the system's leaves it unmarked", () => {
  const root = { dataset: {} };
  applyTheme("dark", root);
  assert.equal(root.dataset.theme, "dark");
  applyTheme("light", root);
  assert.equal(root.dataset.theme, "light");
  applyTheme("system", root);
  assert.equal("theme" in root.dataset, false);
  applyTheme("dark", null);
});

test("lists of names drop empty entries", () => {
  assert.deepEqual(parseNames(null), []);
  assert.deepEqual(parseNames(""), []);
  assert.deepEqual(parseNames("manage,,admin,"), ["manage", "admin"]);
});

test("preferences live under the site's prefix, and storage that refuses is no error", () => {
  const saved = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  try {
    const items = new Map();
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: {
        getItem: (key) => items.get(key) ?? null,
        setItem: (key, value) => items.set(key, value),
        removeItem: (key) => items.delete(key),
      },
    });
    assert.equal(readPreference("theme"), null);
    writePreference("theme", "dark");
    assert.deepEqual([...items], [["meshrmm.theme", "dark"]]);
    assert.equal(readPreference("theme"), "dark");
    writePreference("theme", null);
    assert.equal(items.size, 0);

    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      get() { throw new Error("blocked"); },
    });
    assert.equal(readPreference("theme"), null);
    writePreference("theme", "dark");
  } finally {
    if (saved) Object.defineProperty(globalThis, "localStorage", saved);
    else delete globalThis.localStorage;
  }
});
