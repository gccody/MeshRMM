import assert from "node:assert/strict";
import test from "node:test";
import { enrolledInstaller } from "../features/enrollment/installer.ts";
import { hashParameter } from "../features/auth/next-path.ts";
import {
  detectSupportPlatform,
  groupedCode,
  isLinux,
  macSupportCommand,
  parseCode,
  supportName,
  supportPayload,
  supportState,
  timeLeft,
} from "../features/quick-support/model.ts";

const computer = { joined_at: 1, online: true, check_number: "0421", ip: "203.0.113.5", platform: "windows", reported_name: "<b>PC</b>", reported_user: "Ana", reported_system: "Windows 11", elevated: false, in_session: false, enrollment: null };

test("codes are read however someone writes them, and nothing else is one", () => {
  for (const text of ["123456789", "123 456 789", " 123-456-789 ", "123.456.789"]) assert.equal(parseCode(text), "123456789", text);
  for (const text of ["", "12345678", "1234567890", "12345678a", "١٢٣٤٥٦٧٨٩"]) assert.equal(parseCode(text), null, text);
  assert.equal(groupedCode("123456789"), "123 456 789");
  assert.equal(parseCode(hashParameter("#code=123456789", "code") ?? ""), "123456789");
});

test("the computer goes by its check number, never by the name it reports", () => {
  assert.equal(supportName({ computer }), "Support computer 0421");
  assert.equal(supportName({ computer: null }), "Support computer");
});

test("a session says where it stands", () => {
  assert.equal(supportState({ computer: null }).label, "Waiting for the code");
  assert.equal(supportState({ computer }).label, "Ready");
  assert.equal(supportState({ computer: { ...computer, in_session: true } }).label, "In session");
  assert.equal(supportState({ computer: { ...computer, online: false, in_session: true } }).label, "Offline");
  assert.equal(timeLeft(15 * 60_000, 0), "15 min");
  assert.equal(timeLeft(20_000, 0), "less than a minute");
  assert.equal(timeLeft(8 * 3_600_000, 61_000), "8 hours");
});

test("the page offers the build for the visitor's computer, and none to a phone", () => {
  assert.equal(detectSupportPlatform({ userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" }), "windows-x64");
  assert.equal(detectSupportPlatform({ userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", maxTouchPoints: 0 }), "macos");
  assert.equal(detectSupportPlatform({ userAgent: "Mozilla/5.0 (X11; Linux x86_64)" }), "linux-x64");
  assert.equal(detectSupportPlatform({ userAgent: "Mozilla/5.0 (Linux; Android 15)" }), null);
  assert.ok(isLinux("linux-arm64"));
  assert.ok(!isLinux("macos"));
});

test("the Linux program carries the server and code after the executable", async () => {
  const bytes = new TextEncoder().encode("ELF");
  const file = Buffer.from(await enrolledInstaller({ bytes, slot: null }, supportPayload("https://rmm.example.com", "123456789")).arrayBuffer());
  const config = '{"quick_support":{"server":"https://rmm.example.com","code":"123456789"}}';
  assert.equal(file.subarray(0, 3 + config.length).toString(), `ELF${config}`);
  assert.equal(file.readBigUInt64LE(3 + config.length), BigInt(config.length));
  assert.equal(file.subarray(-20).toString(), "MESHRMM-BOOTSTRAP-V1");
});

test("the Mac command names the server and the code", () => {
  assert.equal(macSupportCommand("https://rmm.example.com", "123456789"), "{ echo CODE=123456789; curl -fsSL https://rmm.example.com/support-macos.sh; } | /bin/sh -s -- https://rmm.example.com");
  assert.equal(macSupportCommand("https://rmm.example.com", ""), "curl -fsSL https://rmm.example.com/support-macos.sh | /bin/sh -s -- https://rmm.example.com");
});
