import assert from "node:assert/strict";
import test from "node:test";
import { preferredViewer, viewerPath } from "../features/remote/links.ts";
import { consoleMonitor, readVideoChoice, saveVideoChoice } from "../features/remote/video-preferences.ts";
import { remoteViewerLink, videoPreferenceKey } from "../features/session/remote-link.ts";

test("Connect defaults to the app and never selects an unavailable browser viewer", () => {
  for (const saved of [null, "", "app", "surprise"]) assert.equal(preferredViewer(saved, null), "app");
  assert.equal(preferredViewer("browser", null), "browser");
  assert.equal(preferredViewer("browser", "No video decoder"), "app");
});

test("recovery preserves the launch target and never carries a handoff or reason into the address", () => {
  const launch = { agentId: "a/b&", background: false, reason: "private", handoff: "secret" };
  assert.equal(viewerPath(launch), "/remote?id=a%2Fb%26");
  assert.equal(viewerPath({ ...launch, background: true }), "/remote?id=a%2Fb%26&mode=background");
  assert.equal(viewerPath({ ...launch, helpRequestId: "h&?" }), "/remote?id=a%2Fb%26&request=h%26%3F");
  assert.equal(viewerPath({ ...launch, support: true, background: true, helpRequestId: "ignored" }), "/support-remote?id=a%2Fb%26");
});

test("a display preference belongs to one server, account and enrolled device", () => {
  const key = (origin = "https://one", user = "tech", id = "laptop") => videoPreferenceKey(origin, user, { id }, false);
  assert.match(key(), /^[0-9a-f]{64}$/u);
  assert.equal(key(), key());
  assert.equal(new Set([key(), key("https://two"), key(undefined, "other"), key(undefined, undefined, "server")]).size, 4);
  assert.equal(videoPreferenceKey("https://one", "tech", { id: "laptop", support: true }, false), null);
  assert.equal(videoPreferenceKey("https://one", "tech", { id: "laptop" }, true), null);
  const link = new URL(remoteViewerLink("secret", "https://one", "id", key()));
  assert.equal(link.searchParams.get("video"), key());
  assert.ok(!link.toString().includes("tech"));
  assert.ok(!new URL(remoteViewerLink("secret", "https://one", "id", null)).searchParams.has("video"));
});

test("a saved console monitor cannot select another desktop or a disconnected monitor", () => {
  const displays = [{ id: 0, session: "Console" }, { id: 5, session: "Background" }, { id: 9, session: { Rdp: { id: 1, user: "Someone" } } }];
  assert.equal(consoleMonitor(displays, 0), 0);
  for (const id of [null, 1, 5, 9]) assert.equal(consoleMonitor(displays, id), null);
});

test("saved picture choices survive a reload and corrupted choices fall back to safe defaults", () => {
  const saved = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const items = new Map();
  try {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: { getItem: (key) => items.get(key) ?? null, setItem: (key, value) => items.set(key, value) },
    });
    const defaults = { monitor: null, quality: { preset: "Auto", bandwidth_limit_bits_per_second: null }, chroma: "Yuv420" };
    const choice = { monitor: 0, quality: { preset: "Sharp", bandwidth_limit_bits_per_second: 1_000_000 }, chroma: "Yuv444" };
    saveVideoChoice(null, choice);
    assert.equal(items.size, 0);
    saveVideoChoice("abc", choice);
    assert.deepEqual(readVideoChoice("abc"), choice);
    assert.deepEqual(readVideoChoice("other"), defaults);
    assert.deepEqual(readVideoChoice(null), defaults);
    for (const raw of ["null", "{", "[]", '{"monitor":-1,"quality":{"preset":"No","bandwidth_limit_bits_per_second":-10},"chroma":"invalid"}']) {
      items.set("meshrmm.video.abc", raw);
      assert.deepEqual(readVideoChoice("abc"), defaults);
    }
  } finally {
    if (saved) Object.defineProperty(globalThis, "localStorage", saved);
    else delete globalThis.localStorage;
  }
});
