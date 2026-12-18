import assert from "node:assert/strict";
import test from "node:test";
import { isSearchShortcut } from "../features/workspace/search-shortcut.ts";

const key = (key, extra = {}) => ({ key, metaKey: false, ctrlKey: false, defaultPrevented: false, target: null, ...extra });

test("Ctrl+K, ⌘K and slash open the device search", () => {
  assert.equal(isSearchShortcut(key("k", { ctrlKey: true })), true);
  assert.equal(isSearchShortcut(key("k", { metaKey: true })), true);
  assert.equal(isSearchShortcut(key("/")), true);
  assert.equal(isSearchShortcut(key("k")), false);
});

test("slash is a character while typing in a field", () => {
  assert.equal(isSearchShortcut(key("/", { target: { tagName: "INPUT" } })), false);
  assert.equal(isSearchShortcut(key("/", { target: { tagName: "TEXTAREA" } })), false);
  assert.equal(isSearchShortcut(key("/", { target: { tagName: "DIV", isContentEditable: true } })), false);
  assert.equal(isSearchShortcut(key("/", { target: { tagName: "CANVAS" } })), true);
});

test("a key the remote screen sent to its device isn't the shortcut", () => {
  assert.equal(isSearchShortcut(key("/", { defaultPrevented: true, target: { tagName: "CANVAS" } })), false);
  assert.equal(isSearchShortcut(key("k", { ctrlKey: true, defaultPrevented: true })), false);
});
