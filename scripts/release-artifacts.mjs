// The Agent and viewer builds a server release ships, described by the
// artifacts.json beside them. The server reads that file to serve the builds
// and to write its update manifest; each build's signature lets installed
// Agents and viewers trust an update whichever server offers it. For a
// Windows build the signature covers its Authenticode digest rather than its
// SHA-256, so it still covers the build once a company's server signs it with
// its own code signing certificate.
//
//   node scripts/release-artifacts.mjs write <dir>
//     Describes the builds in <dir>, signed when MESHRMM_RELEASE_SIGNING_KEY
//     holds the release key's PKCS #8 PEM, unsigned otherwise.
//   node scripts/release-artifacts.mjs verify <dir> [--allow-unsigned]
//     Checks that <dir> holds exactly a complete, signed release.
//   node scripts/release-artifacts.mjs generate-key <private-key.pem>
//     Writes a new signing key and prints its public key.
//   node scripts/release-artifacts.mjs check-key <private-key.pem>
//     Says which of release.json's keys <private-key.pem> is, and fails if it
//     is neither, to check a stored copy of one.
import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, sign, verify } from "node:crypto";
import { readdir, readFile, rm, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { readReleaseConfig } from "./release-config.mjs";

export const MANIFEST = "artifacts.json";
export const SCHEMA_VERSION = 2;

// Each update target (see crates/self-update) and its file.
export const ARTIFACTS = {
  "agent-windows-x64": "meshrmm-agent-windows-x64.exe",
  "agent-windows-arm64": "meshrmm-agent-windows-arm64.exe",
  "client-windows-x64": "meshrmm-remote-windows-x64.exe",
  "client-macos-arm64": "meshrmm-remote-macos-arm64.zip",
  "client-linux-x64": "meshrmm-remote-linux-x64",
  "client-linux-arm64": "meshrmm-remote-linux-arm64",
  "agent-macos": "meshrmm-agent-macos.zip",
  "agent-linux-x64": "meshrmm-agent-linux-x64",
  "agent-linux-arm64": "meshrmm-agent-linux-arm64",
};

// The targets whose signature covers their Authenticode digest
// (crates/self-update's WINDOWS_TARGETS).
export const WINDOWS_TARGETS = new Set(["agent-windows-x64", "agent-windows-arm64", "client-windows-x64"]);

// What a signature covers; crates/self-update's `signed_message` must match.
// `digest` is a Windows build's Authenticode digest, and any other build's
// SHA-256.
export function signedMessage(target, version, digest) {
  const kind = WINDOWS_TARGETS.has(target) ? "meshrmm-release-authenticode-v1" : "meshrmm-release-v1";
  return `${kind}\n${target}\n${version}\n${digest.toLowerCase()}\n`;
}

// The Authenticode digest of the Windows executable `bytes`, in hexadecimal:
// the SHA-256 of the file without its checksum, its certificate table's
// directory entry and the certificate table, as if padded with zeros to a
// multiple of 8 bytes, as signing pads it. Signing the file doesn't change it.
// crates/authenticode's `image_digest` must match.
export function authenticodeDigest(bytes) {
  const invalid = () => {
    throw new Error("not a Windows executable");
  };
  if (bytes.length < 0x40 || bytes[0] !== 0x4d || bytes[1] !== 0x5a) invalid();
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const pe = view.getUint32(0x3c, true);
  if (pe + 24 + 2 > bytes.length || view.getUint32(pe, true) !== 0x4550) invalid();
  const optional = pe + 24;
  const optionalSize = view.getUint16(pe + 20, true);
  const magic = view.getUint16(optional, true);
  if (magic !== 0x10b && magic !== 0x20b) invalid();
  const directories = optional + (magic === 0x10b ? 96 : 112);
  // The certificate table is the fifth data directory.
  const entry = directories + 4 * 8;
  if (entry + 8 > Math.min(optional + optionalSize, bytes.length) || view.getUint32(directories - 4, true) < 5) {
    invalid();
  }
  const checksum = optional + 64;
  const tableOffset = view.getUint32(entry, true);
  const tableSize = view.getUint32(entry + 4, true);
  let end = bytes.length;
  if (tableOffset !== 0 || tableSize !== 0) {
    if (tableOffset % 8 !== 0 || tableSize < 8 || tableOffset + tableSize !== bytes.length) {
      throw new Error("the Windows executable's certificate table is not where Authenticode puts it");
    }
    end = tableOffset;
  }
  return createHash("sha256")
    .update(bytes.subarray(0, checksum))
    .update(bytes.subarray(checksum + 4, entry))
    .update(bytes.subarray(entry + 8, end))
    .update(Buffer.alloc((8 - (end % 8)) % 8))
    .digest("hex");
}

// Which of the release keys the private key in `pem` is.
export function identifyKey(pem, { publicKey, sparePublicKey }) {
  const key = publicKeyHex(createPrivateKey(pem));
  if (key === publicKey) return "signing";
  if (key === sparePublicKey) return "spare";
  throw new Error(`the key's public key, ${key}, is neither of release.json's`);
}

// The raw Ed25519 public key of `key`, in hexadecimal.
export function publicKeyHex(key) {
  return Buffer.from(createPublicKey(key).export({ format: "jwk" }).x, "base64url").toString("hex");
}

function publicKeyObject(hex) {
  return createPublicKey({ key: { kty: "OKP", crv: "Ed25519", x: Buffer.from(hex, "hex").toString("base64url") }, format: "jwk" });
}

// What artifacts.json says of the build of `target` at `path`, besides its
// signature, and the digest its signature covers.
async function describe(target, file, path) {
  const bytes = await readFile(path);
  const artifact = { file, sha256: createHash("sha256").update(bytes).digest("hex") };
  if (!WINDOWS_TARGETS.has(target)) return { artifact, digest: artifact.sha256 };
  try {
    artifact.authenticode_sha256 = authenticodeDigest(bytes);
  } catch (error) {
    throw new Error(`${file}: ${error.message}`);
  }
  return { artifact, digest: artifact.authenticode_sha256 };
}

// Deletes the builds in `directory` that its artifacts.json says are another
// version's: a build script writes only some of the builds, and the others
// would be described as `version` though they were built before it. Returns
// their files.
async function removeOldBuilds(directory, version) {
  let manifest;
  try {
    manifest = JSON.parse(await readFile(join(directory, MANIFEST), "utf8"));
  } catch (error) {
    if (error.code === "ENOENT") return [];
    throw new Error(`could not read ${join(directory, MANIFEST)}: ${error.message}; delete it if it is damaged`);
  }
  if (manifest.version === version) return [];
  const removed = [];
  for (const [target, artifact] of Object.entries(manifest.artifacts ?? {})) {
    const file = ARTIFACTS[target];
    if (!file) continue;
    const path = join(directory, file);
    const bytes = await readFile(path).catch(error => {
      if (error.code === "ENOENT") return null;
      throw error;
    });
    if (bytes && createHash("sha256").update(bytes).digest("hex") === artifact.sha256) {
      await rm(path);
      removed.push(`${file} (${manifest.version})`);
    }
  }
  return removed;
}

// Writes `directory`/artifacts.json for the builds it contains, after
// deleting those it was written for as another version. With `signingKey`,
// which must match `publicKey`, every build is signed.
export async function writeArtifacts(directory, { version, publicKey, signingKey }) {
  let key = null;
  if (signingKey) {
    key = createPrivateKey(signingKey);
    if (publicKeyHex(key) !== publicKey) {
      throw new Error(
        "MESHRMM_RELEASE_SIGNING_KEY is not the key in release.json (or MESHRMM_RELEASE_PUBLIC_KEY)",
      );
    }
  }
  const removed = await removeOldBuilds(directory, version);
  if (removed.length > 0) {
    console.warn(`Deleted another version's builds from ${directory}: ${removed.join(", ")}`);
  }
  const present = new Set(await readdir(directory));
  const artifacts = {};
  for (const [target, file] of Object.entries(ARTIFACTS)) {
    if (!present.has(file)) continue;
    const { artifact, digest } = await describe(target, file, join(directory, file));
    if (key) {
      artifact.signature = sign(null, Buffer.from(signedMessage(target, version, digest)), key).toString("hex");
    }
    artifacts[target] = artifact;
  }
  if (Object.keys(artifacts).length === 0) {
    throw new Error(`${directory} contains none of: ${Object.values(ARTIFACTS).join(", ")}`);
  }
  const manifest = { schema_version: SCHEMA_VERSION, version, artifacts };
  await writeFile(join(directory, MANIFEST), `${JSON.stringify(manifest, null, 2)}\n`, "utf8");
  return manifest;
}

// Throws unless `directory` holds every build of `version`, nothing else, and
// an artifacts.json whose checksums match and whose signatures verify with
// `publicKey`. `allowUnsigned` accepts builds without a signature.
export async function verifyArtifacts(directory, { version, publicKey, allowUnsigned = false }) {
  const manifest = JSON.parse(await readFile(join(directory, MANIFEST), "utf8"));
  if (manifest.schema_version !== SCHEMA_VERSION) {
    throw new Error(`${MANIFEST} schema must be ${SCHEMA_VERSION}`);
  }
  if (manifest.version !== version) {
    throw new Error(`${MANIFEST} version ${manifest.version} does not match ${version}`);
  }
  const key = publicKeyObject(publicKey);
  const targets = Object.keys(manifest.artifacts ?? {});
  for (const [target, file] of Object.entries(ARTIFACTS)) {
    const artifact = manifest.artifacts?.[target];
    if (!artifact) throw new Error(`${MANIFEST} is missing ${target}`);
    if (artifact.file !== file) throw new Error(`${target} must be ${file}`);
    const actual = await describe(target, file, join(directory, file));
    if (artifact.sha256 !== actual.artifact.sha256) {
      throw new Error(`${target} SHA-256 does not match ${file}`);
    }
    if (artifact.authenticode_sha256 !== actual.artifact.authenticode_sha256) {
      throw new Error(`${target} Authenticode digest does not match ${file}`);
    }
    if (artifact.signature === undefined && allowUnsigned) continue;
    const message = Buffer.from(signedMessage(target, version, actual.digest));
    if (
      typeof artifact.signature !== "string" ||
      !verify(null, message, key, Buffer.from(artifact.signature, "hex"))
    ) {
      throw new Error(`${target} is not signed with the release key`);
    }
  }
  if (targets.length !== Object.keys(ARTIFACTS).length) {
    throw new Error(`${MANIFEST} has unexpected targets`);
  }
  const allowed = new Set([MANIFEST, ...Object.values(ARTIFACTS)]);
  const unexpected = (await readdir(directory)).filter(name => !allowed.has(name));
  if (unexpected.length > 0) {
    throw new Error(`${directory} contains unexpected files: ${unexpected.join(", ")}`);
  }
}

async function main() {
  const [command, argument, option] = process.argv.slice(2);
  if (command === "generate-key" && argument) {
    const { privateKey } = generateKeyPairSync("ed25519");
    await writeFile(resolve(argument), privateKey.export({ type: "pkcs8", format: "pem" }), { mode: 0o600, flag: "wx" });
    console.log(publicKeyHex(privateKey));
    return;
  }
  const config = await readReleaseConfig();
  if (command === "check-key" && argument) {
    console.log(`This is the ${identifyKey(await readFile(resolve(argument)), config)} key.`);
    return;
  }
  const directory = argument && resolve(argument);
  if (command === "write" && directory) {
    const signingKey = process.env.MESHRMM_RELEASE_SIGNING_KEY || null;
    const manifest = await writeArtifacts(directory, { ...config, signingKey });
    const targets = Object.keys(manifest.artifacts).join(", ");
    console.log(`Described ${signingKey ? "signed" : "unsigned"} ${targets} ${config.version} in ${join(directory, MANIFEST)}`);
    return;
  }
  if (command === "verify" && directory && (option === undefined || option === "--allow-unsigned")) {
    await verifyArtifacts(directory, { ...config, allowUnsigned: option === "--allow-unsigned" });
    console.log(`Verified every MeshRMM ${config.version} build in ${directory}`);
    return;
  }
  throw new Error(
    "usage: node scripts/release-artifacts.mjs <write <dir> | verify <dir> [--allow-unsigned] | generate-key <private-key.pem> | check-key <private-key.pem>>",
  );
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main();
}
