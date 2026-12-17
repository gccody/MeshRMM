// The upload queue's work, apart from React so tests can drive it: each
// upload from creating it on the device, through its pieces, to the device's
// check, and what each failure on the way means. Imports carry the .ts
// extension so node:test can load this module directly.
import { AuthenticationRequired, RequestError, errorText } from "../../lib/http.ts";
import type { FileAccount, UploadView } from "./model.ts";
import { type Picked, emptyFolders } from "./picked.ts";

// Each request carries this much of a file: under the 100 MB a proxy such
// as Cloudflare allows in a request.
export const UPLOAD_PIECE_BYTES = 64 * 1024 * 1024;
// Times an upload goes on by itself after its connection drops.
export const AUTOMATIC_RESUMES = 3;
// Times an upload waits for room among the transfers streaming now (the
// device's and the user's), longer each time, before it pauses.
export const BUSY_RETRIES = 8;
const BUSY_FIRST_WAIT_MS = 2_000;
const BUSY_LONGEST_WAIT_MS = 60_000;

// What an upload is doing. `verifying` is the browser's own hashing, which
// can still be cancelled; `finishing` is the device checking the file and
// putting it in place, which can't.
export type UploadState =
  | "queued"
  | "waiting"
  | "uploading"
  | "verifying"
  | "finishing"
  | "done"
  | "failed"
  | "paused"
  | "conflict"
  | "cancelled";

export type UploadItem = {
  kind: "upload";
  key: number;
  name: string;
  path: string;
  // The folder it lands in, to refresh when it does.
  folder: string;
  size: number;
  account: FileAccount;
  overwrite: boolean;
  state: UploadState;
  sent: number;
  hashed: number;
  startedAt: number;
  sha256?: string;
  error?: string;
};

// What an upload asks of the server.
export type UploadApi = {
  create(item: UploadItem): Promise<UploadView>;
  status(id: string): Promise<UploadView>;
  // Sends `body`, the bytes from `offset`; `onProgress` gets the bytes of it
  // sent so far. Resolves with how much the device has.
  send(id: string, offset: number, body: Blob, onProgress: (sent: number) => void, signal: AbortSignal): Promise<UploadView>;
  // Checks the file against `sha256` and puts it in place, replacing a file
  // there if `overwrite`.
  finish(id: string, sha256: string, overwrite: boolean): Promise<unknown>;
  cancel(id: string): Promise<unknown>;
};

export type UploaderOptions = {
  // The server, as the page reaches it now.
  api: () => UploadApi;
  // A file's SHA-256 in hex.
  hash: (file: File, onProgress: (bytes: number) => void, signal: AbortSignal) => Promise<string>;
  // Changes how an upload shows.
  update: (key: number, change: Partial<UploadItem>) => void;
  connected: () => boolean;
  // A folder changed: an upload landed in it.
  landed: (folder: string) => void;
  now?: () => number;
  setTimer?: (run: () => void, ms: number) => unknown;
  clearTimer?: (timer: unknown) => void;
};

// Failures an upload resumes after on its own, a few times, while the device
// is online: it went away, or is connected but too busy to take more yet,
// or didn't start the request in time.
const interruptedCodes = new Set(["device_offline", "device_disconnected", "device_timeout", "timed_out", "device_busy", "network", "incomplete", "upload_interrupted"]);

// What an upload throws at itself on noticing it was cancelled.
class Cancelled extends Error {}

// Runs uploads one call of `run` at a time each, and keeps what they need
// between runs: the file, the upload's ID on the server, its hash, and how
// often it has gone on by itself.
export class Uploader {
  readonly #api: () => UploadApi;
  readonly #hash: UploaderOptions["hash"];
  readonly #show: UploaderOptions["update"];
  readonly #connected: () => boolean;
  readonly #landed: (folder: string) => void;
  readonly #now: () => number;
  readonly #setTimer: (run: () => void, ms: number) => unknown;
  readonly #clearTimer: (timer: unknown) => void;
  readonly #files = new Map<number, File>();
  readonly #ids = new Map<number, string>();
  readonly #hashes = new Map<number, Promise<string>>();
  readonly #stops = new Map<number, AbortController>();
  readonly #resumes = new Map<number, number>();
  readonly #busy = new Map<number, number>();
  readonly #timers = new Map<number, unknown>();
  readonly #running = new Set<number>();
  readonly #finishing = new Set<number>();
  readonly #cancelled = new Set<number>();

  constructor(options: UploaderOptions) {
    this.#api = options.api;
    this.#hash = options.hash;
    this.#show = options.update;
    this.#connected = options.connected;
    this.#landed = options.landed;
    this.#now = options.now ?? Date.now;
    this.#setTimer = options.setTimer ?? ((run, ms) => setTimeout(run, ms));
    this.#clearTimer = options.clearTimer ?? ((timer) => clearTimeout(timer as ReturnType<typeof setTimeout>));
  }

  add(key: number, file: File) {
    this.#files.set(key, file);
  }

  // Whether `key` is being worked on now.
  running(key: number) {
    return this.#running.has(key);
  }

  // Uploads `item` as far as it goes, and shows how it ended.
  async run(item: UploadItem): Promise<void> {
    const { key } = item;
    const file = this.#files.get(key);
    if (!file || this.#running.has(key) || this.#cancelled.has(key)) return;
    this.#running.add(key);
    const stop = new AbortController();
    this.#stops.set(key, stop);
    // After each step that waits: a cancelled upload goes no further.
    const going = () => {
      if (stop.signal.aborted) throw new Cancelled();
    };
    const api = this.#api();
    this.#update(key, { state: "uploading", error: undefined, startedAt: this.#now() });
    try {
      let id = this.#ids.get(key);
      let received = 0;
      if (id) {
        try {
          received = (await api.status(id)).received;
        } catch (error) {
          going();
          // The device or server forgot it; start again.
          if (!(error instanceof RequestError && (error.code === "upload_not_found" || error.code === "not_found"))) throw error;
          this.#ids.delete(key);
          id = undefined;
        }
        going();
      }
      if (!id) {
        const created = await api.create(item);
        if (stop.signal.aborted) {
          // Cancelled while the device made it: nothing else will remove it.
          void api.cancel(created.id).catch(() => {});
          throw new Cancelled();
        }
        id = created.id;
        received = created.received;
        this.#ids.set(key, id);
      }
      let hash = this.#hashes.get(key);
      if (!hash) {
        const hashing = this.#hash(file, (hashed) => this.#update(key, { hashed }), stop.signal);
        hash = hashing;
        this.#hashes.set(key, hashing);
        // Its failure surfaces when it's awaited below.
        hashing.catch(() => {
          if (this.#hashes.get(key) === hashing) this.#hashes.delete(key);
        });
      }
      this.#update(key, { sent: received });
      // A piece at a time, so a proxy's limit on request bodies doesn't
      // matter, and a dropped connection costs one piece at most.
      while (received < item.size) {
        const start = received;
        const piece = file.slice(start, Math.min(item.size, start + UPLOAD_PIECE_BYTES));
        const done = await api.send(id, start, piece, (sent) => this.#update(key, { sent: start + sent }), stop.signal);
        going();
        if (done.received <= start) throw new RequestError("The device didn’t take any of the file.", 409, "incomplete");
        received = done.received;
        this.#busy.delete(key);
        this.#update(key, { sent: received });
      }
      this.#update(key, { state: "verifying", sent: item.size });
      const sha256 = await hash;
      going();
      // From here the device puts the file in place, which cancelling
      // couldn't stop.
      this.#finishing.add(key);
      this.#update(key, { state: "finishing" });
      await api.finish(id, sha256, item.overwrite);
      this.#forget(key);
      this.#update(key, { state: "done", sha256 });
      this.#landed(item.folder);
    } catch (error) {
      if (error instanceof Cancelled || stop.signal.aborted) return;
      this.#failed(item, error);
    } finally {
      this.#finishing.delete(key);
      this.#stops.delete(key);
      this.#running.delete(key);
    }
  }

  // Stops an upload for good and removes what the device has of it. Once
  // the device is putting the file in place it's too late, and nothing
  // changes.
  cancel(key: number) {
    if (this.#finishing.has(key) || this.#cancelled.has(key)) return;
    this.#stops.get(key)?.abort();
    const id = this.#ids.get(key);
    this.#forget(key);
    this.#update(key, { state: "cancelled", error: undefined });
    this.#cancelled.add(key);
    if (id) void this.#api().cancel(id).catch(() => {});
  }

  // Goes on with a paused or failed upload, with its tries on its own again.
  resume(key: number) {
    this.#resumes.delete(key);
    this.#busy.delete(key);
    this.#update(key, { state: "queued", error: undefined });
  }

  // Goes on with an upload that found a file at its path, replacing it.
  replace(key: number) {
    this.#update(key, { state: "queued", overwrite: true, error: undefined });
  }

  #update(key: number, change: Partial<UploadItem>) {
    // A cancelled upload stays cancelled, whatever is still under way.
    if (!this.#cancelled.has(key)) this.#show(key, change);
  }

  #forget(key: number) {
    const timer = this.#timers.get(key);
    if (timer !== undefined) this.#clearTimer(timer);
    this.#timers.delete(key);
    this.#files.delete(key);
    this.#ids.delete(key);
    this.#hashes.delete(key);
    this.#resumes.delete(key);
    this.#busy.delete(key);
  }

  #failed(item: UploadItem, error: unknown) {
    const { key } = item;
    const code = error instanceof RequestError ? error.code : undefined;
    if (error instanceof AuthenticationRequired) {
      this.#update(key, { state: "paused", error: "Sign in again to go on." });
    } else if (code === "already_exists") {
      this.#update(key, { state: "conflict", error: undefined });
    } else if (code === "checksum_mismatch") {
      this.#ids.delete(key);
      this.#update(key, { state: "failed", error: errorText(error, "The file arrived damaged.") });
    } else if (code === "too_many_waiting") {
      // Lasts until the user finishes or cancels some: trying again soon
      // wouldn't help.
      this.#update(key, { state: "paused", error: errorText(error, "Too many of your downloads and uploads are waiting.") });
    } else if (code === "too_many_transfers") {
      // As many transfers as allowed are streaming now; one ends soon.
      const tries = this.#busy.get(key) ?? 0;
      if (tries < BUSY_RETRIES) {
        this.#busy.set(key, tries + 1);
        this.#update(key, { state: "waiting", error: undefined });
        const wait = Math.min(BUSY_LONGEST_WAIT_MS, BUSY_FIRST_WAIT_MS * 2 ** tries);
        this.#timers.set(key, this.#setTimer(() => {
          this.#timers.delete(key);
          this.#update(key, { state: "queued" });
        }, wait));
      } else {
        this.#update(key, { state: "paused", error: errorText(error, "Too many transfers are going on.") });
      }
    } else if (code && interruptedCodes.has(code)) {
      const tries = this.#resumes.get(key) ?? 0;
      if (this.#connected() && tries < AUTOMATIC_RESUMES) {
        this.#resumes.set(key, tries + 1);
        this.#update(key, { state: "queued", error: undefined });
      } else {
        this.#update(key, { state: "paused", error: errorText(error, "The connection dropped.") });
      }
    } else {
      this.#update(key, { state: "failed", error: errorText(error, "The upload failed.") });
    }
  }
}

// Makes the folders `picked` holds that no file goes in (files make the
// folders they're in), each with the missing folders above it: `make` gets
// each one's path below the destination. Returns why any couldn't be made.
export async function makeEmptyFolders(picked: Picked, make: (relative: string) => Promise<unknown>): Promise<string[]> {
  const problems: string[] = [];
  for (const relative of emptyFolders(picked)) {
    try {
      await make(relative);
    } catch (error) {
      if (error instanceof AuthenticationRequired) throw error;
      problems.push(errorText(error, `“${relative}” couldn’t be created.`));
    }
  }
  return problems;
}
