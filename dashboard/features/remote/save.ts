// Saving what a session brings to this computer: received files and
// recordings. Where the browser lets the page write into a folder the
// technician chooses (Chrome and Edge), files go straight there. Elsewhere
// they are held in the site's private storage, or in memory where there is
// none, and downloaded once complete: one file as itself, several as a ZIP.
import { mebibytes, type FileWriter, type ReceiveSink } from "./transfer.ts";
import { Crc32, zipBlob, type ZipItem } from "./zip.ts";

// Writes are gathered to this size, as each write to a file is a round trip.
const BUFFER_BYTES = 1024 * 1024;
// What a browser that can only hold files in memory takes at once.
export const MEMORY_LIMIT_BYTES = 2 * 1024 ** 3;
// Space left free in the site's storage.
const STORAGE_RESERVE_BYTES = 256 * 1024 ** 2;
// Folders in the site's storage that held earlier transfers and recordings
// are removed once this old: their downloads have read them by then.
const STAGE_KEPT_MS = 10 * 60_000;
const STAGES = "meshrmm-staged";

export function downloadBlob(blob: Blob, name: string) {
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.rel = "noopener";
  link.hidden = true;
  document.body.append(link);
  link.click();
  link.remove();
  // The download has read the address by then.
  setTimeout(() => URL.revokeObjectURL(url), 60_000);
}

// Gathers writes into larger ones.
class Buffered {
  readonly #flushTo: (data: Uint8Array<ArrayBuffer>) => Promise<void>;
  readonly #buffer = new Uint8Array(BUFFER_BYTES);
  #length = 0;

  constructor(flushTo: (data: Uint8Array<ArrayBuffer>) => Promise<void>) {
    this.#flushTo = flushTo;
  }

  async write(data: Uint8Array) {
    if (this.#length + data.length > BUFFER_BYTES) await this.flush();
    if (data.length >= BUFFER_BYTES) {
      await this.#flushTo(data.slice());
      return;
    }
    this.#buffer.set(data, this.#length);
    this.#length += data.length;
  }

  async flush() {
    if (this.#length === 0) return;
    const data = this.#buffer.slice(0, this.#length);
    this.#length = 0;
    await this.#flushTo(data);
  }
}

// A file being written into a stage; closing gives its contents.
export interface StagedFile {
  write(data: Uint8Array): Promise<void>;
  close(): Promise<Blob>;
  abort(): Promise<void>;
}

// Somewhere to hold files until they are downloaded.
export interface Stage {
  // Held in memory: the browser has no storage the page can write files to.
  readonly memory: boolean;
  file(name: string): Promise<StagedFile>;
  // Space left for files, when the browser says.
  free(): Promise<number | null>;
  discard(): Promise<void>;
}

class MemoryStage implements Stage {
  readonly memory = true;

  async file(): Promise<StagedFile> {
    let chunks: Uint8Array<ArrayBuffer>[] = [];
    const buffered = new Buffered(async (data) => {
      chunks.push(data);
    });
    return {
      write: (data) => buffered.write(data),
      close: async () => {
        await buffered.flush();
        const blob = new Blob(chunks);
        chunks = [];
        return blob;
      },
      abort: async () => {
        chunks = [];
      },
    };
  }

  async free() {
    return null;
  }

  async discard() {}
}

class StorageStage implements Stage {
  readonly memory = false;
  readonly #parent: FileSystemDirectoryHandle;
  readonly #folder: FileSystemDirectoryHandle;
  #names = 0;

  constructor(parent: FileSystemDirectoryHandle, folder: FileSystemDirectoryHandle) {
    this.#parent = parent;
    this.#folder = folder;
  }

  async file(): Promise<StagedFile> {
    // Names in the stage are its own, so any name a transfer brings fits.
    const handle = await this.#folder.getFileHandle(`${(this.#names += 1)}`, { create: true });
    const stream = await handle.createWritable();
    const buffered = new Buffered((data) => stream.write(data));
    return {
      write: (data) => buffered.write(data),
      close: async () => {
        await buffered.flush();
        await stream.close();
        return handle.getFile();
      },
      abort: () => stream.abort().catch(() => undefined),
    };
  }

  async free() {
    const { quota, usage } = await navigator.storage.estimate();
    return quota === undefined ? null : Math.max(0, quota - (usage ?? 0));
  }

  async discard() {
    await this.#parent.removeEntry(this.#folder.name, { recursive: true }).catch(() => undefined);
  }
}

// The site's storage has a folder for files it holds, when the browser lets
// pages write files there.
async function storageRoot(): Promise<FileSystemDirectoryHandle | null> {
  if (typeof FileSystemFileHandle === "undefined" || !("createWritable" in FileSystemFileHandle.prototype)) return null;
  try {
    const root = await navigator.storage.getDirectory();
    return await root.getDirectoryHandle(STAGES, { create: true });
  } catch {
    return null;
  }
}

// Removes stages whose downloads are done.
async function sweep(parent: FileSystemDirectoryHandle, now: number) {
  const old: string[] = [];
  for await (const name of parent.keys()) {
    const started = Number(name.split("-")[0]);
    if (!Number.isFinite(started) || now - started >= STAGE_KEPT_MS) old.push(name);
  }
  await Promise.all(old.map((name) => parent.removeEntry(name, { recursive: true }).catch(() => undefined)));
}

export async function openStage(): Promise<Stage> {
  const parent = await storageRoot();
  if (!parent) return new MemoryStage();
  const now = Date.now();
  await sweep(parent, now).catch(() => undefined);
  try {
    const folder = await parent.getDirectoryHandle(`${now}-${crypto.randomUUID()}`, { create: true });
    return new StorageStage(parent, folder);
  } catch {
    return new MemoryStage();
  }
}

const rootOf = (path: string) => path.split("/")[0];

// Holds received files, then downloads them: a single file as itself,
// anything else as a ZIP named `archive`.
export async function downloadSink(archive: string): Promise<ReceiveSink> {
  const stage = await openStage();
  const items: ZipItem[] = [];
  let open: StagedFile | null = null;
  return {
    async reserve(bytes) {
      if (stage.memory && bytes > MEMORY_LIMIT_BYTES) {
        throw new Error(
          `Files total ${mebibytes(bytes)}; this browser can receive at most ${mebibytes(MEMORY_LIMIT_BYTES)} at once. Use Chrome or Edge, or the MeshRMM Remote app`,
        );
      }
      const free = await stage.free().catch(() => null);
      if (free !== null && free < bytes + STORAGE_RESERVE_BYTES) {
        throw new Error(`Not enough space in the browser's storage: the files need ${mebibytes(bytes)} and ${mebibytes(free)} is free`);
      }
    },
    async folder(path) {
      items.push({ path, data: null, crc: 0 });
    },
    async file(path) {
      const file = await stage.file(path);
      const crc = new Crc32();
      open = file;
      return {
        async write(data) {
          crc.update(data);
          await file.write(data);
        },
        async close() {
          open = null;
          items.push({ path, data: await file.close(), crc: crc.value });
        },
        async abort() {
          open = null;
          await file.abort();
        },
      };
    },
    async finish() {
      const roots = new Set(items.map((item) => rootOf(item.path)));
      const only = items.length === 1 ? items[0] : null;
      if (only?.data) {
        downloadBlob(only.data, only.path);
        return `Downloaded “${only.path}”`;
      }
      const name = roots.size === 1 ? `${[...roots][0]}.zip` : archive;
      downloadBlob(zipBlob(items), name);
      return `Downloaded “${name}”`;
    },
    async abort() {
      await open?.abort();
      await stage.discard();
    },
  };
}

type DirectoryPicker = (options?: { id?: string; mode?: "read" | "readwrite"; startIn?: string }) => Promise<FileSystemDirectoryHandle>;

function directoryPicker(): DirectoryPicker | null {
  const picker: unknown = typeof window === "undefined" ? undefined : (window as unknown as { showDirectoryPicker?: unknown }).showDirectoryPicker;
  return typeof picker === "function" ? (picker as DirectoryPicker).bind(window) : null;
}

// The browser lets the page save into a folder the technician chooses.
export const canChooseFolder = () => directoryPicker() !== null;

// Asks where received files go, in the click that asked for them; null when
// the technician cancels.
export async function chooseFolder(): Promise<FileSystemDirectoryHandle | null> {
  const pick = directoryPicker();
  if (!pick) return null;
  try {
    return await pick({ id: "meshrmm-received", mode: "readwrite", startIn: "downloads" });
  } catch (error) {
    if (error instanceof DOMException && error.name === "AbortError") return null;
    throw error;
  }
}

// Whether `folder` has something called `name`, as its disk compares names:
// on one that ignores case, "a.txt" is taken by "A.txt". A folder of that
// name answers that it isn't a file.
async function exists(folder: FileSystemDirectoryHandle, name: string): Promise<boolean> {
  try {
    await folder.getFileHandle(name);
    return true;
  } catch (error) {
    if (error instanceof DOMException && error.name === "TypeMismatchError") return true;
    if (error instanceof DOMException && error.name === "NotFoundError") return false;
    throw error;
  }
}

// `name`, or `name (2)` and so on while that is taken in `folder`.
async function freeName(folder: FileSystemDirectoryHandle, name: string): Promise<string> {
  const dot = name.lastIndexOf(".");
  const [stem, extension] = dot > 0 ? [name.slice(0, dot), name.slice(dot)] : [name, ""];
  for (let count = 1; count <= 100; count += 1) {
    const candidate = count === 1 ? name : `${stem} (${count})${extension}`;
    if (!(await exists(folder, candidate))) return candidate;
  }
  throw new Error(`could not find a free name for “${name}”`);
}

// Writes received files into `folder`, each item the transfer holds under a
// name not taken there; a transfer that fails leaves nothing behind. Inside
// the folders it makes, each item gets a name not taken too, as two the
// device tells apart (by case, say) may be one name on this disk: the
// second is saved beside the first rather than over it.
export function folderSink(folder: FileSystemDirectoryHandle): ReceiveSink {
  // The folders received, by their path in the transfer.
  const folders = new Map<string, FileSystemDirectoryHandle>();
  // What the transfer created in `folder`.
  const created: string[] = [];
  let open: FileSystemWritableFileStream | null = null;

  // The folder `path` goes in, and its name there.
  async function place(path: string): Promise<[FileSystemDirectoryHandle, string]> {
    const slash = path.lastIndexOf("/");
    if (slash < 0) {
      const name = await freeName(folder, path);
      created.push(name);
      return [folder, name];
    }
    const parent = folders.get(path.slice(0, slash));
    if (!parent) throw new Error("parent directory missing");
    return [parent, await freeName(parent, path.slice(slash + 1))];
  }

  return {
    async reserve() {},
    async folder(path) {
      const [parent, name] = await place(path);
      folders.set(path, await parent.getDirectoryHandle(name, { create: true }));
    },
    async file(path) {
      const [parent, name] = await place(path);
      const stream = await (await parent.getFileHandle(name, { create: true })).createWritable();
      open = stream;
      const buffered = new Buffered((data) => stream.write(data));
      const writer: FileWriter = {
        write: (data) => buffered.write(data),
        async close() {
          open = null;
          await buffered.flush();
          await stream.close();
        },
        async abort() {
          open = null;
          await stream.abort().catch(() => undefined);
        },
      };
      return writer;
    },
    async finish() {
      return created.length === 1 ? `Saved “${created[0]}” in “${folder.name}”` : `Saved ${created.length} items in “${folder.name}”`;
    },
    async abort() {
      await open?.abort().catch(() => undefined);
      open = null;
      await Promise.all(created.map((name) => folder.removeEntry(name, { recursive: true }).catch(() => undefined)));
    },
  };
}
