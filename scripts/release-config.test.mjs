import assert from "node:assert/strict";
import test from "node:test";

import { assertKeyTrusted, assertNotOlder, compareVersions, readReleaseConfig, releaseKeys } from "./release-config.mjs";

test("the checked-in release configuration is valid", async () => {
  const config = await readReleaseConfig({});
  assert.match(config.version, /^\d+\.\d+\.\d+/);
  assert.match(config.publicKey, /^[0-9a-f]{64}$/);
});

test("a development key replaces the release key", async () => {
  const key = "AB".repeat(32);
  assert.equal((await readReleaseConfig({ MESHRMM_RELEASE_PUBLIC_KEY: key })).publicKey, key.toLowerCase());
  // It replaces the spare too, so a development build trusts no other key.
  assert.equal((await readReleaseConfig({ MESHRMM_RELEASE_PUBLIC_KEY: key })).sparePublicKey, null);
  await assert.rejects(readReleaseConfig({ MESHRMM_RELEASE_PUBLIC_KEY: "abc" }), /32 bytes/);
});

test("a release may name a spare key, another than its signing key", () => {
  const [first, second] = ["1a".repeat(32), "2B".repeat(32)];
  assert.deepEqual(releaseKeys({ signing_public_key: first }), { publicKey: first, sparePublicKey: null });
  assert.deepEqual(releaseKeys({ signing_public_key: first, spare_public_key: second }), {
    publicKey: first,
    sparePublicKey: second.toLowerCase(),
  });
  assert.throws(() => releaseKeys({ signing_public_key: first, spare_public_key: first.toUpperCase() }), /must differ/);
  for (const spare_public_key of ["", "abc", null]) {
    assert.throws(() => releaseKeys({ signing_public_key: first, spare_public_key }), /32 bytes/);
  }
});

test("a release must be signed with a key the last release's builds trust", () => {
  const [first, second, third] = ["1a".repeat(32), "2b".repeat(32), "3c".repeat(32)];
  const previous = { version: "1.0.0", signing_public_key: first, spare_public_key: second };
  assertKeyTrusted(first, previous);
  assertKeyTrusted(second, previous);
  assert.throws(() => assertKeyTrusted(third, previous), /of 1.0.0 don't trust/);
  // A release from before there was a spare.
  assert.throws(() => assertKeyTrusted(second, { version: "0.8.0", signing_public_key: first }), /of 0.8.0 don't trust/);
});

test("semantic release ordering handles stable and prerelease versions", () => {
  assert.equal(compareVersions("0.2.1", "0.2.0"), 1);
  assert.equal(compareVersions("0.3.0", "0.2.99"), 1);
  assert.equal(compareVersions("1.0.0", "1.0.0"), 0);
  assert.equal(compareVersions("1.0.0-beta.2", "1.0.0-beta.1"), 1);
  assert.equal(compareVersions("1.0.0", "1.0.0-rc.1"), 1);
  assert.equal(compareVersions("1.0.0-alpha", "1.0.0-alpha.1"), -1);
});

test("a republish must not be older than the published release", () => {
  assertNotOlder("0.2.8", "0.2.8");
  assertNotOlder("0.3.0", "0.2.8");
  assert.throws(() => assertNotOlder("0.2.7", "0.2.8"), /older than the published 0.2.8/);
  assert.throws(() => assertNotOlder("0.2.8-rc.1", "0.2.8"), /older/);
});
