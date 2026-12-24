// Builds an enrolled Agent installer. For Windows, the build the server
// publishes with the enrollment written into it: into the enrollment slot of
// its signature when the server signs the Windows builds with its company's
// certificate, which keeps that signature valid, or else after the build,
// with a trailer the Agent reads from the end of its own file. For macOS and
// Linux, a terminal command, since appending to a signed Mac app would break
// its signature.
export type AgentPlatform = WindowsPlatform | "macos" | "linux";
// Windows installs from a downloaded installer, one for each architecture.
export type WindowsPlatform = "windows-x64" | "windows-arm64";

export function isWindowsPlatform(platform: AgentPlatform): platform is WindowsPlatform {
  return platform === "windows-x64" || platform === "windows-arm64";
}

export type AgentInstallerBootstrap = {
  server: string;
  install_token: string;
  expires_at_unix_ms: number;
};

// What makes the Agent a Quick Support program
// (agent/src/quick_support/mod.rs). The program asks for a code it lacks.
export type QuickSupportPayload = { quick_support: { server: string; code: string } };

// The server's update manifest lists each build it ships with its SHA-256.
export const UPDATE_MANIFEST = "/downloads/update-manifest.json";

export const INSTALLER_ASSETS: Record<WindowsPlatform, { label: string; binary: string; target: string; fileName: string }> = {
  "windows-x64": {
    label: "Windows 10/11 (x64)",
    binary: "/downloads/meshrmm-agent-windows-x64.exe",
    target: "agent-windows-x64",
    fileName: "MeshRMM-Agent-Setup-Windows-x64.exe",
  },
  "windows-arm64": {
    label: "Windows 11 (ARM64)",
    binary: "/downloads/meshrmm-agent-windows-arm64.exe",
    target: "agent-windows-arm64",
    fileName: "MeshRMM-Agent-Setup-Windows-ARM64.exe",
  },
};

export const ENROLLMENT_MAGIC = "MESHRMM-BOOTSTRAP-V1";

// The commands that install the Mac and Linux Agents from the server at
// `origin`. The Agent reads the authorization as hexadecimal JSON, which needs
// no quoting, and gets it in front of the script: every user of the computer
// can read the arguments of its programs. A script that can't be downloaded
// fails the command, which a deployment tool goes by. Without `sudo`, for what
// already runs as root, such as Jamf's scripts.
export function macInstallCommand(origin: string, bootstrap: AgentInstallerBootstrap, { sudo = true } = {}): string {
  const { base, authorization } = installArguments(origin, bootstrap);
  return `{ echo AUTHORIZATION=${authorization}; curl -fsSL ${base}/install-agent-macos.sh || echo exit 1; } | ${sudo ? "sudo " : ""}/bin/sh -s -- ${base}`;
}

export function linuxInstallCommand(origin: string, bootstrap: AgentInstallerBootstrap, { sudo = true } = {}): string {
  const { base, authorization } = installArguments(origin, bootstrap);
  return `{ echo AUTHORIZATION=${authorization}; curl -fsSL ${base}/install-agent-linux.sh || echo exit 1; } | ${sudo ? "sudo " : ""}sh -s -- ${base}`;
}

// The command line that installs a downloaded Windows installer unattended,
// as Group Policy, Intune or a script runs it: already elevated, with no
// window, reporting through its exit code, and leaving an installed Agent
// alone.
export function windowsQuietCommand(platform: WindowsPlatform): string {
  return `${INSTALLER_ASSETS[platform].fileName} --quiet`;
}

function installArguments(origin: string, bootstrap: AgentInstallerBootstrap) {
  const authorization = Array.from(new TextEncoder().encode(JSON.stringify(bootstrap)), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
  return { base: origin.replace(/\/+$/, ""), authorization };
}

type ManifestRelease = { sha256?: unknown; authenticode?: { sha256?: unknown } | null };

// The SHA-256 the update manifest gives the build the server publishes for
// `target`, or null when it lists none: the build the server signed with its
// company's certificate, which it serves in place of the release's, if it
// lists one.
export function publishedChecksum(manifest: unknown, target: string): string | null {
  const releases = (manifest as { releases?: Record<string, ManifestRelease> } | null)?.releases;
  const release = releases?.[target];
  const checksum = release?.authenticode ? release.authenticode.sha256 : release?.sha256;
  return typeof checksum === "string" && /^[a-fA-F0-9]{64}$/.test(checksum) ? checksum.toLowerCase() : null;
}

export async function sha256Hex(data: ArrayBuffer): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", data);
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

// How a signed build's signature encodes its enrollment slot, up to the slot
// itself, which follows: the bytes crates/authenticode/src/enrollment.rs
// writes. They occur once in the signature.
export const ENROLLMENT_SLOT_HEADER = new Uint8Array([
  0x30, 0x82, 0x08, 0x2c, 0x06, 0x22, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x14, 0x01, 0xbe, 0x40, 0x93, 0x7a, 0xe4, 0x10,
  0x81, 0xd8, 0x70, 0x83, 0xdb, 0x4e, 0x81, 0x8d, 0x33, 0x82, 0x91, 0x60, 0x85, 0xf8, 0xff, 0x0e, 0x86, 0xe5, 0x8b,
  0x70, 0x02, 0x31, 0x82, 0x08, 0x04, 0x04, 0x82, 0x08, 0x00,
]);
export const ENROLLMENT_SLOT_BYTES = 2048;

const NOT_AN_INSTALLER = "The published Agent installer is not a valid Windows executable.";

// Where the Windows executable `bytes` keeps its Authenticode signature, its
// certificate table, or null when it is unsigned.
export function certificateTable(bytes: Uint8Array): { start: number; end: number } | null {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const u16 = (offset: number) => (offset + 2 <= bytes.length ? view.getUint16(offset, true) : -1);
  const u32 = (offset: number) => (offset + 4 <= bytes.length ? view.getUint32(offset, true) : -1);
  const pe = u32(0x3c);
  if (u16(0) !== 0x5a4d || pe < 0 || u32(pe) !== 0x4550) throw new Error(NOT_AN_INSTALLER);
  const optional = pe + 24;
  const magic = u16(optional);
  // Where the data directories start, for PE32 and PE32+.
  const directories = magic === 0x10b ? optional + 96 : magic === 0x20b ? optional + 112 : -1;
  if (directories < 0) throw new Error(NOT_AN_INSTALLER);
  // The fifth directory, the certificate table, must be in the optional header.
  if (u32(directories - 4) < 5 || u16(pe + 20) < directories + 40 - optional) return null;
  const start = u32(directories + 32);
  const size = u32(directories + 36);
  if (start < 0 || size < 0) throw new Error(NOT_AN_INSTALLER);
  if (size === 0) return null;
  if (start + size !== bytes.length) throw new Error("The published Agent installer's signature is malformed.");
  return { start, end: start + size };
}

// The offset of the only `needle` in `bytes` from `start` to `end`, or null
// when there is none or more than one.
function findOnce(bytes: Uint8Array, needle: Uint8Array, start: number, end: number): number | null {
  let found: number | null = null;
  for (let at = bytes.indexOf(needle[0], start); at >= 0 && at + needle.length <= end; at = bytes.indexOf(needle[0], at + 1)) {
    if (needle.every((byte, index) => bytes[at + index] === byte)) {
      if (found !== null) return null;
      found = at;
    }
  }
  return found;
}

// A Windows build the server publishes, and where its enrollment goes: the
// offset of the empty enrollment slot in its signature when the server signed
// it, or null when it is unsigned and the enrollment follows it.
export type InstallerBuild = { bytes: Uint8Array<ArrayBuffer>; slot: number | null };

// `binary` as an InstallerBuild, if it can carry an enrollment: unsigned, or
// signed by this server, with its enrollment slot empty.
export function installerBuild(binary: ArrayBuffer): InstallerBuild {
  const bytes = new Uint8Array(binary);
  const table = certificateTable(bytes);
  if (!table) return { bytes, slot: null };
  const header = findOnce(bytes, ENROLLMENT_SLOT_HEADER, table.start, table.end);
  const slot = header === null ? -1 : header + ENROLLMENT_SLOT_HEADER.length;
  if (slot < 0 || slot + ENROLLMENT_SLOT_BYTES > table.end || bytes.subarray(slot, slot + ENROLLMENT_SLOT_BYTES).some((byte) => byte !== 0)) {
    throw new Error("The published Agent installer is signed, but not by this server.");
  }
  return { bytes, slot };
}

// `build` carrying `payload`: an enrollment, or a Quick Support code. When
// the server signed it, the payload goes into its enrollment slot: its length
// as a big-endian u32, the config, then zeros; the signature doesn't cover
// the slot, so it stays valid. Otherwise:
// binary || config JSON || u64 little-endian config length || magic
export function enrolledInstaller(build: InstallerBuild, payload: AgentInstallerBootstrap | QuickSupportPayload): Blob {
  const config = new TextEncoder().encode(JSON.stringify(payload));
  const type = "application/vnd.microsoft.portable-executable";
  if (build.slot !== null) {
    if (config.length > ENROLLMENT_SLOT_BYTES - 4) {
      throw new Error("The Agent installer authorization is too large.");
    }
    const bytes = build.bytes.slice();
    new DataView(bytes.buffer).setUint32(build.slot, config.length, false);
    bytes.set(config, build.slot + 4);
    return new Blob([bytes], { type });
  }
  const magic = new TextEncoder().encode(ENROLLMENT_MAGIC);
  const trailer = new Uint8Array(8 + magic.length);
  new DataView(trailer.buffer).setBigUint64(0, BigInt(config.length), true);
  trailer.set(magic, 8);
  return new Blob([build.bytes, config, trailer], { type });
}

// Fetches the Windows build the server publishes for `platform`, and checks
// that it can carry an enrollment, before the server authorizes one for it.
export async function fetchInstallerBuild(platform: WindowsPlatform): Promise<InstallerBuild> {
  return installerBuild(await fetchPublishedBuild(INSTALLER_ASSETS[platform]));
}

// Fetches a build the server publishes, and checks it against the update
// manifest's SHA-256. While the server is signing its Windows builds with its
// company's certificate, or when it could not, it says so instead, and that
// is the error.
export async function fetchPublishedBuild(asset: { binary: string; target: string }): Promise<ArrayBuffer> {
  const [binaryResponse, manifestResponse] = await Promise.all([
    fetch(asset.binary, { cache: "no-store" }),
    fetch(UPDATE_MANIFEST, { cache: "no-store" }),
  ]);
  if (binaryResponse.status === 503) {
    const answer = (await binaryResponse.json().catch(() => null)) as { error?: unknown } | null;
    throw new Error(typeof answer?.error === "string" ? answer.error : "The Agent installer is not available yet. Try again in a few minutes.");
  }
  if (!binaryResponse.ok || !manifestResponse.ok) {
    throw new Error("The selected Agent installer has not been published yet.");
  }
  const binary = await binaryResponse.arrayBuffer();
  const expectedChecksum = publishedChecksum(await manifestResponse.json(), asset.target);
  if (!expectedChecksum) {
    throw new Error("The published Agent installer checksum is invalid.");
  }
  if ((await sha256Hex(binary)) !== expectedChecksum) {
    throw new Error("The Agent installer failed its SHA-256 integrity check.");
  }
  return binary;
}

// Fetches the build for `platform` and saves it enrolled with `bootstrap`.
export async function downloadEnrolledInstaller(platform: WindowsPlatform, bootstrap: AgentInstallerBootstrap) {
  saveEnrolledInstaller(platform, await fetchInstallerBuild(platform), bootstrap);
}

// Saves `build`, from fetchInstallerBuild, enrolled with `bootstrap`.
export function saveEnrolledInstaller(platform: WindowsPlatform, build: InstallerBuild, bootstrap: AgentInstallerBootstrap) {
  saveBuild(enrolledInstaller(build, bootstrap), INSTALLER_ASSETS[platform].fileName);
}

export function saveBuild(build: Blob, fileName: string) {
  const downloadUrl = URL.createObjectURL(build);
  const link = document.createElement("a");
  link.href = downloadUrl;
  link.download = fileName;
  document.body.appendChild(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(downloadUrl), 1_000);
}
