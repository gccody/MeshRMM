// Stand-ins for the Agent and viewer builds, for testing a server package
// without building them: a minimal Windows executable for each Windows target,
// whose Authenticode digest scripts/release-artifacts.mjs can compute, and a
// line of text for every other target.
//
//   node scripts/stand-in-builds.mjs <dir>
//     Writes a stand-in for every build into <dir>.
import { writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { ARTIFACTS, WINDOWS_TARGETS } from "./release-artifacts.mjs";

// A minimal PE32+ executable holding `code`, as crates/authenticode's
// testing::pe makes it.
export function minimalPe(code) {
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
  headers.writeUInt32LE(rawSize, optional + 4);
  headers.writeUInt32LE(0x1000, optional + 16);
  headers.writeUInt32LE(0x1000, optional + 20);
  headers.writeBigUInt64LE(0x140000000n, optional + 24);
  headers.writeUInt32LE(0x1000, optional + 32);
  headers.writeUInt32LE(0x200, optional + 36);
  headers.writeUInt16LE(6, optional + 40);
  headers.writeUInt16LE(6, optional + 48);
  headers.writeUInt32LE(0x1000 + Math.ceil(rawSize / 0x1000) * 0x1000, optional + 56);
  headers.writeUInt32LE(0x200, optional + 60);
  headers.writeUInt16LE(3, optional + 68);
  headers.writeUInt16LE(0x8160, optional + 70);
  headers.writeBigUInt64LE(0x100000n, optional + 72);
  headers.writeBigUInt64LE(0x1000n, optional + 80);
  headers.writeBigUInt64LE(0x100000n, optional + 88);
  headers.writeBigUInt64LE(0x1000n, optional + 96);
  headers.writeUInt32LE(16, optional + 108);
  const section = optional + 240;
  headers.write(".text", section, "latin1");
  headers.writeUInt32LE(rawSize, section + 8);
  headers.writeUInt32LE(0x1000, section + 12);
  headers.writeUInt32LE(rawSize, section + 16);
  headers.writeUInt32LE(0x200, section + 20);
  headers.writeUInt32LE(0x60000020, section + 36);
  const body = Buffer.alloc(rawSize, 0xcc);
  Buffer.from(code).copy(body);
  return Buffer.concat([headers, body]);
}

// The stand-in for the build of `target`.
export function standIn(target) {
  const text = `${ARTIFACTS[target]} stand-in`;
  return WINDOWS_TARGETS.has(target) ? minimalPe(text) : Buffer.from(text);
}

// Writes a stand-in for every build into `directory`.
export async function writeStandIns(directory) {
  for (const [target, file] of Object.entries(ARTIFACTS)) {
    await writeFile(join(directory, file), standIn(target));
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const directory = process.argv[2];
  if (!directory || process.argv.length > 3) {
    throw new Error("usage: node scripts/stand-in-builds.mjs <dir>");
  }
  await writeStandIns(resolve(directory));
}
