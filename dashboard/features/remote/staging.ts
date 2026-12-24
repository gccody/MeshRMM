// The site's private storage, where files being received and recordings are
// held until they are downloaded. Each transfer or recording has a folder
// there, its stage. What a stage holds came from someone's computer, so it is
// removed once its download has read it: by the page that made it, or, when
// that page was closed first, by the next page of the site to open.

// How long after its last write a stage is kept, for its download to read it.
export const STAGE_KEPT_MS = 10 * 60_000;
const STAGES = "meshrmm-staged";

const lockName = (stage: string) => `${STAGES}/${stage}`;

// The folder the stages are in, when the browser lets pages write files
// there; null too when it isn't there and `create` is off.
async function stagesFolder(create: boolean): Promise<FileSystemDirectoryHandle | null> {
  if (typeof FileSystemFileHandle === "undefined" || !("createWritable" in FileSystemFileHandle.prototype)) return null;
  try {
    const root = await navigator.storage.getDirectory();
    return await root.getDirectoryHandle(STAGES, { create });
  } catch {
    return null;
  }
}

// Holds the stage's lock until the returned function is called or the page
// closes, so no other page removes it meanwhile.
function lock(stage: string): Promise<() => void> {
  return new Promise((resolve, reject) => {
    navigator.locks.request(lockName(stage), () => new Promise<void>((release) => resolve(release))).catch(reject);
  });
}

// When the stage was last written to, or made.
async function lastWritten(name: string, folder: FileSystemDirectoryHandle): Promise<number> {
  let last = Number(name.split("-")[0]) || 0;
  for await (const entry of folder.values()) {
    if (entry.kind === "file") last = Math.max(last, (await (entry as FileSystemFileHandle).getFile()).lastModified);
  }
  return last;
}

// Removes the stages no page is using whose downloads are done.
export async function sweepStages(now = Date.now()): Promise<void> {
  const stages = await stagesFolder(false);
  if (!stages) return;
  try {
    const { held = [] } = await navigator.locks.query();
    const inUse = new Set(held.map(({ name }) => name));
    const old: string[] = [];
    for await (const [name, entry] of stages.entries()) {
      if (inUse.has(lockName(name))) continue;
      if (entry.kind === "directory" && now - (await lastWritten(name, entry as FileSystemDirectoryHandle)) < STAGE_KEPT_MS) continue;
      old.push(name);
    }
    await Promise.all(old.map((name) => stages.removeEntry(name, { recursive: true }).catch(() => undefined)));
  } catch {
    // Another page may be removing the same ones; the next sweep looks again.
  }
}

// A new stage's folder, and what removes it; null when the browser has no
// storage for one.
export async function createStage(): Promise<{ folder: FileSystemDirectoryHandle; remove: () => Promise<void> } | null> {
  const stages = await stagesFolder(true);
  if (!stages) return null;
  await sweepStages();
  const name = `${Date.now()}-${crypto.randomUUID()}`;
  let release: (() => void) | undefined;
  try {
    release = await lock(name);
    const folder = await stages.getDirectoryHandle(name, { create: true });
    return {
      folder,
      remove: async () => {
        await stages.removeEntry(name, { recursive: true }).catch(() => undefined);
        release?.();
      },
    };
  } catch {
    release?.();
    return null;
  }
}
