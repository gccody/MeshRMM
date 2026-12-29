import assert from "node:assert/strict";
import test from "node:test";
import { initialPlatform, remainingTime, unpackInstaller } from "../features/enrollment/progress.ts";

test("Add device suggests an Agent platform, including both Windows architectures", () => {
  assert.equal(initialPlatform({ userAgent: "Windows NT 10.0; Win64; x64" }), "windows-x64");
  assert.equal(initialPlatform({ userAgent: "Windows NT 10.0; ARM64" }), "windows-arm64");
  assert.equal(initialPlatform({ userAgent: "Macintosh; Intel Mac OS X" }), "macos");
  assert.equal(initialPlatform({ userAgentData: { platform: "Linux" } }), "linux");
  assert.equal(initialPlatform({ userAgent: "X11; Linux aarch64" }), "linux");
  // A phone or tablet is choosing a build for another computer.
  assert.equal(initialPlatform({ userAgent: "Android; Linux" }), "windows-x64");
  assert.equal(initialPlatform({ userAgent: "Macintosh", maxTouchPoints: 5 }), "windows-x64");
});

test("the countdown uses server duration even when the browser clock differs", () => {
  const requestedAt = 100_000;
  const issuedAt = 1_800_000_000_000;
  const bootstrap = { server: "https://example.com", install_token: "one-time", expires_at_unix_ms: issuedAt + 1_800_000 };
  const issued = { ...bootstrap, issued_at_unix_ms: issuedAt, device_id: "abc" };
  const result = unpackInstaller(issued, requestedAt);
  assert.deepEqual(result.bootstrap, bootstrap);
  assert.equal(result.deviceId, "abc");
  assert.equal(remainingTime(result.expiresAt, requestedAt), "30:00");
  assert.equal(remainingTime(result.expiresAt, requestedAt + 1_000), "29:59");
  assert.equal(remainingTime(result.expiresAt, result.expiresAt - 1), "0:01");
  assert.equal(remainingTime(result.expiresAt, result.expiresAt), null);
  assert.equal(remainingTime(result.expiresAt, result.expiresAt + 1_000), null);
});
