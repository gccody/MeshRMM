import assert from "node:assert/strict";
import { createHash, createPrivateKey, generateKeyPairSync, sign } from "node:crypto";
import { mkdtemp, readFile, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  ARTIFACTS,
  MANIFEST,
  WINDOWS_TARGETS,
  authenticodeDigest,
  identifyKey,
  publicKeyHex,
  signedMessage,
  verifyArtifacts,
  writeArtifacts,
} from "./release-artifacts.mjs";
import { minimalPe as pe } from "./stand-in-builds.mjs";

const version = "1.2.0";
const { privateKey } = generateKeyPairSync("ed25519");
const signingKey = privateKey.export({ type: "pkcs8", format: "pem" });
const publicKey = publicKeyHex(privateKey);

// `file` with `signature` in a certificate table, as signing adds it: the file
// padded to 8 bytes, then a WIN_CERTIFICATE, and the checksum set.
function signed(file, signature) {
  const padded = Buffer.concat([file, Buffer.alloc((8 - (file.length % 8)) % 8)]);
  const length = Math.ceil((8 + signature.length) / 8) * 8;
  const certificate = Buffer.alloc(length);
  certificate.writeUInt32LE(length, 0);
  certificate.writeUInt16LE(0x200, 4);
  certificate.writeUInt16LE(2, 6);
  signature.copy(certificate, 8);
  const result = Buffer.concat([padded, certificate]);
  const optional = 0x84 + 20;
  result.writeUInt32LE(0x1234, optional + 64);
  result.writeUInt32LE(padded.length, optional + 112 + 4 * 8);
  result.writeUInt32LE(length, optional + 112 + 4 * 8 + 4);
  return result;
}

// A directory with a build for every target, or for `targets`.
async function builds(t, targets = Object.keys(ARTIFACTS)) {
  const directory = await mkdtemp(join(tmpdir(), "meshrmm-artifacts-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  for (const target of targets) {
    const build = WINDOWS_TARGETS.has(target) ? pe(`${target} build`) : `${target} build`;
    await writeFile(join(directory, ARTIFACTS[target]), build);
  }
  return directory;
}

// The key crates/self-update's tests verify these signatures with.
const vectorKey = createPrivateKey({
  key: Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), Buffer.alloc(32, 7)]),
  format: "der",
  type: "pkcs8",
});

test("signatures match the Rust test vector", () => {
  assert.equal(publicKeyHex(vectorKey), "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c");
  const digest = createHash("sha256").update("agent").digest("hex");
  assert.equal(
    sign(null, Buffer.from(signedMessage("agent-linux-x64", "1.2.0", digest)), vectorKey).toString("hex"),
    "c3cdf966c781e0a32da7d8c4f4b8d6adab2795d5aafc93c56391a316202ecaf186e433b8b42131fa671c3b12eca784fa081524f270317acd12a61497315e1301",
  );
});

test("a Windows signature covers the Authenticode digest of the Rust test vector", () => {
  const digest = authenticodeDigest(pe("agent"));
  assert.equal(digest, "a0fb38498576f25b199feb4251a118fb3c72ef25595ab9e5aa4472335b52154c");
  assert.equal(
    sign(null, Buffer.from(signedMessage("agent-windows-x64", "1.2.0", digest)), vectorKey).toString("hex"),
    "62ea647fd2dc709f5a626ed45ab2a3ca9d461dabc6bb8768bfa4253dc07655a2562e13f211f6d038bfba85191285dd79fcd2d120cf96154336b1fdbf2e28ee0e",
  );
  // The Windows message is its own, so a signature of one kind of digest
  // never passes for the other.
  assert.notEqual(signedMessage("agent-windows-x64", version, digest), signedMessage("agent-linux-x64", version, digest));
});

test("signing a Windows build doesn't change its Authenticode digest", () => {
  for (const code of ["agent", "a".repeat(0x201)]) {
    const unsigned = pe(code);
    const digest = authenticodeDigest(unsigned);
    assert.equal(authenticodeDigest(signed(unsigned, Buffer.from("a signature"))), digest);
    // An unsigned file is hashed as signing pads it to 8 bytes.
    const odd = Buffer.concat([unsigned, Buffer.from("abc")]);
    assert.equal(authenticodeDigest(signed(odd, Buffer.from("another"))), authenticodeDigest(odd));
    assert.notEqual(authenticodeDigest(odd), digest);
  }
  const changed = pe("agent");
  changed[0x200] ^= 1;
  assert.notEqual(authenticodeDigest(changed), authenticodeDigest(pe("agent")));
  // Data after the certificate table isn't where Authenticode puts it.
  assert.throws(() => authenticodeDigest(Buffer.concat([signed(pe("agent"), Buffer.from("x")), Buffer.from("!")])));
  assert.throws(() => authenticodeDigest(Buffer.from("agent")), /not a Windows executable/);
});

test("a signed, complete release verifies", async t => {
  const directory = await builds(t);
  const manifest = await writeArtifacts(directory, { version, publicKey, signingKey });
  assert.equal(manifest.version, version);
  assert.deepEqual(Object.keys(manifest.artifacts).sort(), Object.keys(ARTIFACTS).sort());
  await verifyArtifacts(directory, { version, publicKey });
});

test("a stored private key is known as the signing or the spare key", () => {
  const spare = generateKeyPairSync("ed25519").privateKey;
  const pem = spare.export({ type: "pkcs8", format: "pem" });
  const keys = { publicKey, sparePublicKey: publicKeyHex(spare) };
  assert.equal(identifyKey(signingKey, keys), "signing");
  assert.equal(identifyKey(pem, keys), "spare");
  assert.throws(() => identifyKey(pem, { publicKey, sparePublicKey: null }), /neither/);
});

test("the spare key signs nothing until it is the signing key", async t => {
  const directory = await builds(t);
  const spare = generateKeyPairSync("ed25519").privateKey;
  const pem = spare.export({ type: "pkcs8", format: "pem" });
  const sparePublicKey = publicKeyHex(spare);
  await assert.rejects(writeArtifacts(directory, { version, publicKey, sparePublicKey, signingKey: pem }), /not the key/);
  await writeArtifacts(directory, { version, publicKey: sparePublicKey, signingKey: pem });
  await verifyArtifacts(directory, { version, publicKey: sparePublicKey });
});

test("a signing key must match the release key", async t => {
  const directory = await builds(t);
  const other = generateKeyPairSync("ed25519").privateKey.export({ type: "pkcs8", format: "pem" });
  await assert.rejects(writeArtifacts(directory, { version, publicKey, signingKey: other }), /not the key/);
});

test("unsigned builds verify only when allowed", async t => {
  const directory = await builds(t);
  await writeArtifacts(directory, { version, publicKey });
  await assert.rejects(verifyArtifacts(directory, { version, publicKey }), /not signed/);
  await verifyArtifacts(directory, { version, publicKey, allowUnsigned: true });
});

test("a local build describes only what it built", async t => {
  const directory = await builds(t, ["agent-windows-x64"]);
  const manifest = await writeArtifacts(directory, { version, publicKey });
  assert.deepEqual(Object.keys(manifest.artifacts), ["agent-windows-x64"]);
  await assert.rejects(verifyArtifacts(directory, { version, publicKey, allowUnsigned: true }), /missing/);
  await assert.rejects(writeArtifacts(await builds(t, []), { version, publicKey }), /contains none/);
});

test("a new version leaves out the last one's builds", async t => {
  const directory = await builds(t, ["client-linux-x64", "agent-linux-x64", "agent-linux-arm64"]);
  await writeArtifacts(directory, { version, publicKey, signingKey });
  // Written again as the same version, all of them stay.
  assert.equal(Object.keys((await writeArtifacts(directory, { version, publicKey })).artifacts).length, 3);

  await writeFile(join(directory, ARTIFACTS["agent-linux-x64"]), "the new version's build");
  const manifest = await writeArtifacts(directory, { version: "1.3.0", publicKey, signingKey });
  assert.deepEqual(Object.keys(manifest.artifacts), ["agent-linux-x64"]);
  await assert.rejects(readFile(join(directory, ARTIFACTS["client-linux-x64"])), { code: "ENOENT" });
});

test("verification refuses tampered, mislabeled or extra files", async t => {
  const directory = await builds(t);
  await writeArtifacts(directory, { version, publicKey, signingKey });
  await assert.rejects(verifyArtifacts(directory, { version: "1.2.1", publicKey }), /does not match/);

  await writeFile(join(directory, "notes.txt"), "");
  await assert.rejects(verifyArtifacts(directory, { version, publicKey }), /unexpected files: notes.txt/);
  await unlink(join(directory, "notes.txt"));

  const manifest = JSON.parse(await readFile(join(directory, MANIFEST), "utf8"));
  // Re-signing a build under another version doesn't carry its signature.
  manifest.version = "9.9.9";
  await writeFile(join(directory, MANIFEST), JSON.stringify(manifest));
  await assert.rejects(verifyArtifacts(directory, { version: "9.9.9", publicKey }), /not signed/);

  await writeFile(join(directory, MANIFEST), JSON.stringify({ ...manifest, version }));
  await writeFile(join(directory, ARTIFACTS["agent-macos"]), "tampered");
  await assert.rejects(verifyArtifacts(directory, { version, publicKey }), /agent-macos SHA-256/);
});

test("a Windows build is described and signed by its Authenticode digest", async t => {
  const directory = await builds(t);
  const manifest = await writeArtifacts(directory, { version, publicKey, signingKey });
  for (const [target, artifact] of Object.entries(manifest.artifacts)) {
    const bytes = await readFile(join(directory, artifact.file));
    assert.equal(artifact.authenticode_sha256, WINDOWS_TARGETS.has(target) ? authenticodeDigest(bytes) : undefined);
  }

  // A changed Authenticode digest is caught even when the SHA-256 is fixed up.
  const listed = JSON.parse(await readFile(join(directory, MANIFEST), "utf8"));
  listed.artifacts["agent-windows-x64"].authenticode_sha256 = "0".repeat(64);
  await writeFile(join(directory, MANIFEST), JSON.stringify(listed));
  await assert.rejects(verifyArtifacts(directory, { version, publicKey }), /agent-windows-x64 Authenticode digest/);

  await writeFile(join(directory, ARTIFACTS["client-windows-x64"]), "not an executable");
  await assert.rejects(writeArtifacts(directory, { version, publicKey }), /meshrmm-remote-windows-x64.exe: not a Windows executable/);
});
