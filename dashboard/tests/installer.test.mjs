import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import {
  ENROLLMENT_MAGIC,
  ENROLLMENT_SLOT_BYTES,
  ENROLLMENT_SLOT_HEADER,
  INSTALLER_ASSETS,
  UPDATE_MANIFEST,
  certificateTable,
  enrolledInstaller,
  fetchInstallerBuild,
  installerBuild,
  isWindowsPlatform,
  linuxInstallCommand,
  macInstallCommand,
  publishedChecksum,
  sha256Hex,
} from "../features/enrollment/installer.ts";

const digest = "ab".repeat(32);
const bootstrap = { server: "https://rmm.example.com", install_token: "ab".repeat(32), expires_at_unix_ms: 1_700_000_000_000 };

// A minimal x64 Windows executable around `code`, as
// crates/authenticode/src/testing.rs builds one.
function pe(code) {
  const headers = Buffer.alloc(0x200);
  const rawSize = Math.max(Math.ceil(code.length / 0x200) * 0x200, 0x200);
  headers.write("MZ", 0, "latin1");
  headers.writeUInt32LE(0x80, 0x3c);
  headers.write("PE\0\0", 0x80, "latin1");
  const coff = 0x84;
  headers.writeUInt16LE(0x8664, coff);
  headers.writeUInt16LE(1, coff + 2);
  headers.writeUInt16LE(240, coff + 16);
  headers.writeUInt16LE(0x22, coff + 18);
  const optional = coff + 20;
  headers.writeUInt16LE(0x20b, optional);
  headers.writeUInt32LE(0x200, optional + 60);
  headers.writeUInt32LE(16, optional + 108);
  const section = optional + 240;
  headers.write(".text", section, "latin1");
  headers.writeUInt32LE(rawSize, section + 16);
  headers.writeUInt32LE(0x200, section + 20);
  const body = Buffer.alloc(rawSize, 0xcc);
  Buffer.from(code).copy(body);
  return Buffer.concat([headers, body]);
}

// `file` with `signature` in its certificate table, as signing adds it.
function signed(file, signature) {
  const padded = Buffer.concat([file, Buffer.alloc((8 - (file.length % 8)) % 8)]);
  const length = Math.ceil((8 + signature.length) / 8) * 8;
  const certificate = Buffer.alloc(length);
  certificate.writeUInt32LE(length, 0);
  certificate.writeUInt16LE(0x200, 4);
  certificate.writeUInt16LE(2, 6);
  signature.copy(certificate, 8);
  const result = Buffer.concat([padded, certificate]);
  const directory = 0x84 + 20 + 112 + 4 * 8;
  result.writeUInt32LE(padded.length, directory);
  result.writeUInt32LE(length, directory + 4);
  return result;
}

// A build a server signed: its signature has the enrollment slot, empty,
// among other attributes.
function serverSigned(code = "agent") {
  const before = Buffer.from([0x30, 0x82, 0x01, 0x00, 0x06, 0x09, 0x2a, 0x86, 0x48]);
  const after = Buffer.from([0x31, 0x00, 0x04, 0x02, 0x00, 0x00]);
  return signed(pe(code), Buffer.concat([before, ENROLLMENT_SLOT_HEADER, Buffer.alloc(ENROLLMENT_SLOT_BYTES), after]));
}

const bytesOf = async (blob) => Buffer.from(await blob.arrayBuffer());
// The ArrayBuffer of exactly `bytes`, as fetch gives one.
const bufferOf = (bytes) => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length);

test("Windows installs from an installer for its architecture; macOS and Linux from a command", () => {
  assert.ok(isWindowsPlatform("windows-x64"));
  assert.ok(isWindowsPlatform("windows-arm64"));
  assert.ok(!isWindowsPlatform("macos"));
  assert.ok(!isWindowsPlatform("linux"));
  assert.equal(INSTALLER_ASSETS["windows-arm64"].target, "agent-windows-arm64");
  assert.equal(INSTALLER_ASSETS["windows-arm64"].binary, "/downloads/meshrmm-agent-windows-arm64.exe");
});

test("the published checksum is the update manifest's SHA-256 for the target", () => {
  const manifest = (sha256, authenticode = null) => ({
    schema_version: 4,
    releases: { "agent-windows-x64": { sha256, authenticode_sha256: "cd".repeat(32), authenticode } },
  });
  assert.equal(publishedChecksum(manifest(digest), "agent-windows-x64"), digest);
  assert.equal(publishedChecksum(manifest(digest.toUpperCase()), "agent-windows-x64"), digest);
  assert.equal(publishedChecksum(manifest(digest), "agent-macos"), null);
  assert.equal(publishedChecksum(manifest("ab".repeat(31)), "agent-windows-x64"), null);
  assert.equal(publishedChecksum(manifest("zz".repeat(32)), "agent-windows-x64"), null);
  assert.equal(publishedChecksum(null, "agent-windows-x64"), null);
  assert.equal(publishedChecksum({}, "agent-windows-x64"), null);
  // A server that signs the Windows builds serves its signed build instead.
  const companyBuild = { url: "https://rmm.example.com/downloads/authenticode/meshrmm-agent-windows-x64.exe", sha256: "EF".repeat(32) };
  assert.equal(publishedChecksum(manifest(digest, companyBuild), "agent-windows-x64"), "ef".repeat(32));
  assert.equal(publishedChecksum(manifest(digest, { ...companyBuild, sha256: "nope" }), "agent-windows-x64"), null);
});

test("the digest is lowercase hex SHA-256", async () => {
  const data = new TextEncoder().encode("MeshRMM");
  assert.equal(await sha256Hex(data.buffer), createHash("sha256").update(data).digest("hex"));
});

test("an unsigned build's enrollment follows it with its length and magic at the end", async () => {
  const binary = new Uint8Array(pe("agent"));
  assert.equal(certificateTable(binary), null);
  const build = installerBuild(binary.buffer);
  assert.equal(build.slot, null);
  const installer = enrolledInstaller(build, bootstrap);
  assert.equal(installer.type, "application/vnd.microsoft.portable-executable");

  const bytes = new Uint8Array(await installer.arrayBuffer());
  const magic = new TextEncoder().encode(ENROLLMENT_MAGIC);
  const config = new TextEncoder().encode(JSON.stringify(bootstrap));
  assert.equal(bytes.length, binary.length + config.length + 8 + magic.length);
  assert.deepEqual(bytes.subarray(0, binary.length), binary);
  assert.deepEqual(bytes.subarray(bytes.length - magic.length), magic);

  const lengthOffset = bytes.length - magic.length - 8;
  const configLength = new DataView(bytes.buffer, lengthOffset, 8).getBigUint64(0, true);
  assert.equal(configLength, BigInt(config.length));
  const configBytes = bytes.subarray(lengthOffset - config.length, lengthOffset);
  assert.deepEqual(JSON.parse(new TextDecoder().decode(configBytes)), bootstrap);
});

test("a signed build's enrollment goes in its signature's enrollment slot", async () => {
  const build = serverSigned();
  const table = certificateTable(build);
  assert.deepEqual(table, { start: build.readUInt32LE(0x84 + 20 + 144), end: build.length });
  const checked = installerBuild(bufferOf(build));
  const slot = build.indexOf(Buffer.from(ENROLLMENT_SLOT_HEADER)) + ENROLLMENT_SLOT_HEADER.length;
  assert.equal(checked.slot, slot);
  const installer = await bytesOf(enrolledInstaller(checked, bootstrap));
  // Nothing moves: the slot holds the enrollment's length, then the
  // enrollment, then zeros.
  assert.equal(installer.length, build.length);
  const config = Buffer.from(JSON.stringify(bootstrap));
  assert.equal(installer.readUInt32BE(slot), config.length);
  assert.deepEqual(installer.subarray(slot + 4, slot + 4 + config.length), config);
  assert.ok(installer.subarray(slot + 4 + config.length, slot + ENROLLMENT_SLOT_BYTES).every((byte) => byte === 0));
  assert.deepEqual(installer.subarray(0, slot), build.subarray(0, slot));
  assert.deepEqual(installer.subarray(slot + ENROLLMENT_SLOT_BYTES), build.subarray(slot + ENROLLMENT_SLOT_BYTES));
  // The build it was made from is unchanged.
  assert.ok(checked.bytes.subarray(slot, slot + ENROLLMENT_SLOT_BYTES).every((byte) => byte === 0));
  // An enrollment the slot can't hold.
  const large = { ...bootstrap, server: `https://${"a".repeat(ENROLLMENT_SLOT_BYTES)}.example.com` };
  assert.throws(() => enrolledInstaller(checked, large), /authorization is too large/);
});

test("a build signed some other way, or damaged, is refused", () => {
  const refused = (bytes, message) => assert.throws(() => installerBuild(bufferOf(bytes)), message);
  // Signed, but with no slot, or two.
  refused(signed(pe("agent"), Buffer.alloc(64, 1)), /signed, but not by this server/);
  const twice = Buffer.concat([ENROLLMENT_SLOT_HEADER, Buffer.alloc(ENROLLMENT_SLOT_BYTES)]);
  refused(signed(pe("agent"), Buffer.concat([twice, twice])), /signed, but not by this server/);
  // A slot that isn't empty.
  const used = serverSigned();
  used[used.indexOf(Buffer.from(ENROLLMENT_SLOT_HEADER)) + ENROLLMENT_SLOT_HEADER.length + 3] = 1;
  refused(used, /signed, but not by this server/);
  // Data after the signature.
  refused(Buffer.concat([serverSigned(), Buffer.from("MESHRMM")]), /signature is malformed/);
  // Not an executable at all.
  refused(Buffer.from("#!/bin/sh\n"), /not a valid Windows executable/);
  const notPe = pe("agent");
  notPe.write("XX", 0x80, "latin1");
  refused(notPe, /not a valid Windows executable/);
});

test("a build that can't carry an enrollment is refused before one is authorized", async (context) => {
  // What the server publishes: the build, and the manifest with its SHA-256.
  let published;
  context.mock.method(globalThis, "fetch", async (url) => {
    if (url === UPDATE_MANIFEST) {
      const sha256 = createHash("sha256").update(published).digest("hex");
      return Response.json({ schema_version: 4, releases: { "agent-windows-x64": { sha256 } } });
    }
    assert.equal(url, INSTALLER_ASSETS["windows-x64"].binary);
    return new Response(published);
  });
  published = signed(pe("agent"), Buffer.alloc(64, 1));
  await assert.rejects(fetchInstallerBuild("windows-x64"), /signed, but not by this server/);
  published = serverSigned();
  const build = await fetchInstallerBuild("windows-x64");
  assert.equal(build.slot, published.indexOf(Buffer.from(ENROLLMENT_SLOT_HEADER)) + ENROLLMENT_SLOT_HEADER.length);
  published = pe("agent");
  assert.equal((await fetchInstallerBuild("windows-x64")).slot, null);
});

test("the Mac install command passes the enrollment as hex JSON", () => {
  const bootstrap = { server: "https://rmm.example.com", install_token: "ab".repeat(32), expires_at_unix_ms: 1 };
  const command = macInstallCommand("https://rmm.example.com/", bootstrap);
  const match = command.match(/^\{ echo AUTHORIZATION=([0-9a-f]+); curl -fsSL https:\/\/rmm\.example\.com\/install-agent-macos\.sh \|\| echo exit 1; \} \| sudo \/bin\/sh -s -- https:\/\/rmm\.example\.com$/);
  assert.ok(match, command);
  assert.deepEqual(JSON.parse(Buffer.from(match[1], "hex").toString("utf8")), bootstrap);
});

test("the Linux install command passes the same enrollment to the Linux script", () => {
  const bootstrap = { server: "https://rmm.example.com", install_token: "ab".repeat(32), expires_at_unix_ms: 1 };
  const command = linuxInstallCommand("https://rmm.example.com/", bootstrap);
  const match = command.match(/^\{ echo AUTHORIZATION=([0-9a-f]+); curl -fsSL https:\/\/rmm\.example\.com\/install-agent-linux\.sh \|\| echo exit 1; \} \| sudo sh -s -- https:\/\/rmm\.example\.com$/);
  assert.ok(match, command);
  assert.deepEqual(JSON.parse(Buffer.from(match[1], "hex").toString("utf8")), bootstrap);
  assert.ok(macInstallCommand("https://rmm.example.com", bootstrap).includes(`=${match[1]};`));
});
