// File transfers in a session (crates/file-transfer), from the viewer's
// side. The technician sends files to the device's Documents folder or
// drops them on a window there, and asks for the device's files with
// Receive files: the Agent opens a file picker on the device's screen, and
// what is picked there comes to this computer.
//
// A transfer is ordered messages, each acknowledged: Begin, Totals, then for
// each item an Entry and, for a file, its Chunks and an EndEntry with its
// SHA-256, then Finish. The sender keeps a window of messages
// unacknowledged, and waits for Begin, Totals and Finish to be accepted
// before going on. The viewer takes files only into Documents and only
// after the technician asked for them, so a device can't push files onto
// the technician's computer.
import { Sha256 } from "../../lib/sha256.ts";
import type { FileDestination, FileMessage } from "./protocol.ts";

export const FILE_CHUNK_BYTES = 32 * 1024;
// Unacknowledged messages a sender keeps in flight.
export const SEND_WINDOW = 16;
// How long a sender waits for an acknowledgement.
export const ACK_TIMEOUT_MS = 120_000;
export const TRANSFER_LIMIT_BYTES = 64 * 1024 ** 3;
export const CLIPBOARD_LIMIT_BYTES = 512 * 1024 ** 2;
export const MAX_ENTRIES = 100_000;
const MAX_DEPTH = 128;
// The id of the Agent's Error saying that files it was asked for aren't
// coming: no transfer has it, as transfers are numbered by the time.
export const PEER_PICK_ID = 0n;
// Files are taken into Documents this long after the technician asked.
export const PEER_PICK_WINDOW_MS = 15 * 60_000;
// Requests for files kept at once.
const MAX_PICKS = 4;
// Transfers waiting to be sent.
const MAX_QUEUED = 8;
// Transfers that ended here, whose remaining messages are ignored.
const ENDED_KEPT = 8;
// Drops remembered after the device took them.
const DROPS_KEPT = 32;
// How much of a file is read at a time.
const READ_BYTES = 1024 * 1024;
// How often progress through a file's chunks is shown.
const PROGRESS_INTERVAL_MS = 100;

// The time in nanoseconds, as transfers are numbered, never the same twice.
let lastId = 0n;
export function transferId(now = Date.now()): bigint {
  const id = BigInt(Math.floor(now)) * 1_000_000n;
  lastId = id > lastId ? id : lastId + 1n;
  return lastId;
}

// Names Windows reserves in every folder, with any extension.
function reservedOnWindows(component: string): boolean {
  const stem = component.split(".")[0].replace(/ +$/u, "").toUpperCase();
  if (["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].includes(stem)) return true;
  return /^(COM|LPT)[0-9¹²³]$/u.test(stem);
}

const utf8 = new TextEncoder();

// Why `path`, a `/`-separated path inside a transfer, can't be created on
// both Windows and macOS, or null when it can.
export function pathProblem(path: string): string | null {
  const length = utf8.encode(path).length;
  if (length === 0 || length > 4096) return "invalid path length";
  for (const component of path.split("/")) {
    if (
      !component
      || utf8.encode(component).length > 255
      || component === "."
      || component === ".."
      // eslint-disable-next-line no-control-regex
      || /[\u0000-\u001f<>:"\\|?*]/u.test(component)
      || /[. ]$/u.test(component)
    ) {
      return `“${component}” is not a valid file name`;
    }
    if (reservedOnWindows(component)) return `“${component}” is a reserved Windows file name`;
  }
  return null;
}

export const isClipboard = (destination: FileDestination) =>
  destination === "Clipboard" || (typeof destination === "object" && "ClipboardPaste" in destination);

export function mebibytes(bytes: number): string {
  return bytes >= 1024 ** 3 ? `${(bytes / 1024 ** 3).toFixed(1)} GiB` : `${Math.ceil(bytes / 1024 ** 2)} MiB`;
}

// Why a transfer of `bytes` can't go to `destination`, or null.
export function limitProblem(destination: FileDestination, bytes: number): string | null {
  if (isClipboard(destination)) {
    return bytes > CLIPBOARD_LIMIT_BYTES
      ? `Copied files total ${mebibytes(bytes)}, over the ${mebibytes(CLIPBOARD_LIMIT_BYTES)} clipboard limit; use Send files instead`
      : null;
  }
  return bytes > TRANSFER_LIMIT_BYTES ? `Files total ${mebibytes(bytes)}, over the ${mebibytes(TRANSFER_LIMIT_BYTES)} transfer limit` : null;
}

export type Progress = {
  bytes: number;
  totalBytes: number;
  entries: number;
  totalEntries: number;
  // The item being sent or received.
  name: string;
};

const START: Progress = { bytes: 0, totalBytes: 0, entries: 0, totalEntries: 0, name: "" };

// How far a transfer has got, from 0 to 100: by bytes, or by items when the
// files are empty.
export function progressPercent(progress: Progress): number {
  const fraction = progress.totalBytes === 0 ? progress.entries / Math.max(1, progress.totalEntries) : progress.bytes / progress.totalBytes;
  return Math.min(100, Math.max(0, fraction * 100));
}

export function progressText(progress: Progress): string {
  const mib = (bytes: number) => (bytes / 1024 ** 2).toFixed(1);
  return `${progressPercent(progress).toFixed(0)}% — ${mib(progress.bytes)} of ${mib(progress.totalBytes)} MiB · ${progress.entries}/${progress.totalEntries} items`;
}

// One item to send, by its path inside the transfer: a folder, or a file
// and its data.
export type SendEntry = { path: string; size: number | null; data: Blob | null };

// The items to send for files with paths relative to what was chosen
// (`Photos/2026/beach.jpg`) and empty folders: each folder once, before
// anything in it. Throws when one can't be sent.
export function sendEntries(files: readonly { relative: string; file: Blob }[], emptyFolders: readonly string[] = []): SendEntry[] {
  const folders = new Set<string>();
  const add = (folder: string) => {
    const parts = folder.split("/");
    for (let depth = 1; depth <= parts.length; depth += 1) folders.add(parts.slice(0, depth).join("/"));
  };
  for (const folder of emptyFolders) add(folder);
  for (const { relative } of files) {
    const slash = relative.lastIndexOf("/");
    if (slash > 0) add(relative.slice(0, slash));
  }
  const depth = (path: string) => path.split("/").length;
  const entries: SendEntry[] = [...folders]
    .sort((a, b) => depth(a) - depth(b) || (a < b ? -1 : 1))
    .map((path) => ({ path, size: null, data: null }));
  const seen = new Set(folders);
  for (const { relative, file } of files) {
    if (seen.has(relative)) throw new Error(`“${relative}” was chosen twice`);
    seen.add(relative);
    entries.push({ path: relative, size: file.size, data: file });
  }
  if (entries.length === 0) throw new Error("Nothing was chosen");
  if (entries.length > MAX_ENTRIES) throw new Error("folder tree is too large");
  for (const entry of entries) {
    if (depth(entry.path) > MAX_DEPTH) throw new Error("folder tree is too large");
    const problem = pathProblem(entry.path);
    if (problem) throw new Error(problem);
  }
  return entries;
}

export const totalBytes = (entries: readonly SendEntry[]) => entries.reduce((sum, entry) => sum + (entry.size ?? 0), 0);

// What a transfer holds, for its status line: the one item chosen, or how
// many.
export function describeEntries(entries: readonly SendEntry[]): string {
  const roots = entries.filter((entry) => !entry.path.includes("/"));
  return roots.length === 1 ? `“${roots[0].path}”` : `${roots.length} items`;
}

// Sends one transfer: `send` writes a message to the device, and the
// device's answers come through `acknowledged` and `refused`.
export class TransferSender {
  readonly id: bigint;
  readonly #entries: readonly SendEntry[];
  readonly #destination: FileDestination;
  readonly #send: (message: FileMessage) => void;
  readonly #onProgress: (progress: Progress) => void;
  #unacknowledged = 0;
  // Acknowledgements not waited for yet.
  #acknowledged = 0;
  #waiting: { resolve: () => void; reject: (error: Error) => void; timer: ReturnType<typeof setTimeout> } | null = null;
  #failure: Error | null = null;
  // The device answered with an error, so it knows the transfer ended.
  refusedByPeer = false;

  constructor(id: bigint, entries: readonly SendEntry[], destination: FileDestination, send: (message: FileMessage) => void, onProgress: (progress: Progress) => void) {
    this.id = id;
    this.#entries = entries;
    this.#destination = destination;
    this.#send = send;
    this.#onProgress = onProgress;
  }

  acknowledged() {
    this.#acknowledged += 1;
    this.#settle(null);
  }

  refused(reason: string) {
    this.refusedByPeer = true;
    this.fail(new Error(`the device refused the files: ${reason}`));
  }

  fail(error: Error) {
    this.#failure ??= error;
    this.#settle(this.#failure);
  }

  #settle(error: Error | null) {
    const waiting = this.#waiting;
    if (!waiting) return;
    this.#waiting = null;
    clearTimeout(waiting.timer);
    if (error) waiting.reject(error);
    else waiting.resolve();
  }

  // Waits for the next acknowledgement.
  async #answer(): Promise<void> {
    while (this.#acknowledged === 0) {
      if (this.#failure) throw this.#failure;
      await new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => this.fail(new Error("the device stopped answering")), ACK_TIMEOUT_MS);
        this.#waiting = { resolve, reject, timer };
      });
    }
    this.#acknowledged -= 1;
  }

  // Sends one message, then waits until the window has room or, for a
  // message that settles the transfer, until it is accepted.
  async #put(message: FileMessage) {
    if (this.#failure) throw this.#failure;
    this.#send(message);
    this.#unacknowledged += 1;
    const settles = typeof message === "object" && ("Begin" in message || "Totals" in message || "Finish" in message);
    const limit = settles ? 1 : SEND_WINDOW;
    while (this.#unacknowledged >= limit) {
      await this.#answer();
      this.#unacknowledged -= 1;
    }
  }

  async run(): Promise<void> {
    const id = this.id;
    const progress: Progress = { ...START, totalBytes: totalBytes(this.#entries), totalEntries: this.#entries.length };
    const problem = limitProblem(this.#destination, progress.totalBytes);
    if (problem) throw new Error(problem);
    await this.#put({ Begin: { id, destination: this.#destination } });
    await this.#put({ Totals: { id, bytes: progress.totalBytes, entries: progress.totalEntries } });
    let reported = 0;
    for (const entry of this.#entries) {
      progress.entries += 1;
      progress.name = entry.path;
      this.#onProgress({ ...progress });
      await this.#put({ Entry: { id, path: entry.path, size: entry.size } });
      if (entry.size === null || !entry.data) continue;
      const hash = new Sha256();
      let sent = 0;
      // A slice at a time, so a large file never sits whole in memory. A
      // file that grew since it was chosen is cut at its size then.
      while (sent < entry.size) {
        const slice = new Uint8Array(await entry.data.slice(sent, Math.min(entry.size, sent + READ_BYTES)).arrayBuffer());
        if (slice.length === 0) break;
        for (let at = 0; at < slice.length; at += FILE_CHUNK_BYTES) {
          const data = slice.subarray(at, at + FILE_CHUNK_BYTES);
          hash.update(data);
          await this.#put({ Chunk: { id, data } });
          progress.bytes += data.length;
          if (progress.bytes - reported >= READ_BYTES) {
            reported = progress.bytes;
            this.#onProgress({ ...progress });
          }
        }
        sent += slice.length;
      }
      if (sent !== entry.size) throw new Error(`${entry.path} changed while it was being sent`);
      await this.#put({ EndEntry: { id, sha256: hash.digest() } });
    }
    this.#onProgress({ ...progress });
    await this.#put({ Finish: { id } });
  }
}

// Where received files go: a folder on this computer the technician chose,
// or a download once they have all arrived.
export interface ReceiveSink {
  // Refuses a transfer that won't fit, before any file opens.
  reserve(bytes: number): Promise<void>;
  folder(path: string): Promise<void>;
  file(path: string, size: number): Promise<FileWriter>;
  // Every file arrived and matched: puts them in place, and says where.
  finish(): Promise<string>;
  // The transfer failed: leaves nothing of it behind.
  abort(): Promise<void>;
}

export interface FileWriter {
  write(data: Uint8Array): Promise<void>;
  close(): Promise<void>;
  abort(): Promise<void>;
}

const sameBytes = (a: Uint8Array, b: Uint8Array) => a.length === b.length && a.every((byte, index) => byte === b[index]);

// One transfer being received, checked as the native viewer checks it.
export class IncomingTransfer {
  readonly id: bigint;
  readonly progress: Progress = { ...START };
  readonly #sink: ReceiveSink;
  readonly #folders = new Set<string>();
  readonly #paths = new Set<string>();
  #file: { writer: FileWriter; remaining: number; hash: Sha256 } | null = null;
  #declared = 0;

  constructor(id: bigint, sink: ReceiveSink) {
    this.id = id;
    this.#sink = sink;
  }

  async accept(message: FileMessage): Promise<void> {
    const progress = this.progress;
    if (typeof message !== "object") throw new Error("unexpected transfer packet");
    if ("Totals" in message) {
      const { bytes, entries } = message.Totals;
      if (progress.totalEntries !== 0 || entries <= 0 || entries > MAX_ENTRIES) throw new Error("invalid transfer totals");
      const problem = limitProblem("Documents", bytes);
      if (problem) throw new Error(problem);
      await this.#sink.reserve(bytes);
      progress.totalBytes = bytes;
      progress.totalEntries = entries;
    } else if ("Entry" in message) {
      const { path, size } = message.Entry;
      if (progress.totalEntries === 0) throw new Error("transfer totals are missing");
      progress.name = path;
      if (this.#file) throw new Error("previous file is unfinished");
      if (progress.entries >= progress.totalEntries) throw new Error("more entries than announced");
      progress.entries += 1;
      const problem = pathProblem(path);
      if (problem) throw new Error(problem);
      if (size !== null) {
        this.#declared += size;
        if (this.#declared > progress.totalBytes) throw new Error("files are larger than announced");
      }
      const slash = path.lastIndexOf("/");
      if (slash >= 0 && !this.#folders.has(path.slice(0, slash))) throw new Error("parent directory missing");
      if (this.#paths.has(path)) throw new Error(`“${path}” arrived twice`);
      this.#paths.add(path);
      if (size === null) {
        await this.#sink.folder(path);
        this.#folders.add(path);
      } else {
        this.#file = { writer: await this.#sink.file(path, size), remaining: size, hash: new Sha256() };
      }
    } else if ("Chunk" in message) {
      const { data } = message.Chunk;
      if (data.length === 0 || data.length > FILE_CHUNK_BYTES) throw new Error("invalid chunk size");
      const file = this.#file;
      if (!file) throw new Error("no open file");
      if (data.length > file.remaining) throw new Error("file exceeds declared size");
      await file.writer.write(data);
      file.hash.update(data);
      file.remaining -= data.length;
      progress.bytes += data.length;
    } else if ("EndEntry" in message) {
      const file = this.#file;
      if (!file) throw new Error("no open file");
      this.#file = null;
      if (file.remaining !== 0 || !sameBytes(file.hash.digest(), message.EndEntry.sha256)) {
        await file.writer.abort();
        throw new Error("file checksum or size mismatch");
      }
      await file.writer.close();
    } else {
      throw new Error("unexpected transfer packet");
    }
  }

  // Every item arrived: puts them in place and says where.
  async finish(): Promise<string> {
    const progress = this.progress;
    if (this.#file || this.#paths.size === 0 || progress.entries !== progress.totalEntries || progress.bytes !== progress.totalBytes) {
      throw new Error("incomplete transfer");
    }
    return this.#sink.finish();
  }

  async abort() {
    const file = this.#file;
    this.#file = null;
    await file?.writer.abort().catch(() => undefined);
    await this.#sink.abort().catch(() => undefined);
  }
}

// What the technician sees of the session's transfers.
export type TransfersState = {
  // The device's Agent takes transfers on this connection.
  available: boolean;
  sending: Progress | null;
  receiving: Progress | null;
  // Transfers waiting behind the one being sent.
  queued: number;
  // The latest outcome or problem, for the files menu.
  status: string;
  // The technician asked for files and none have come yet.
  awaitingPick: boolean;
};

export const IDLE_TRANSFERS: TransfersState = { available: false, sending: null, receiving: null, queued: 0, status: "", awaitingPick: false };

type Job = { entries: SendEntry[]; destination: FileDestination };

// Opens where the files the technician asked for go, once they start
// arriving.
export type OpenSink = () => Promise<ReceiveSink>;

export type TransfersOptions = {
  // Writes a message to the device, in order.
  send: (message: FileMessage) => void;
  // Whether the technician syncs the clipboard.
  clipboardSync: () => boolean;
  onChange: (state: TransfersState) => void;
  now?: () => number;
};

// A transfer the device began, refused before any of it is taken: the
// message is the reason the device gets, and `notice` what the technician
// sees when that differs (empty for nothing).
class Refusal extends Error {
  readonly notice: string | null;
  constructor(reason: string, notice: string | null = null) {
    super(reason);
    this.notice = notice;
  }
}

type TransferMessage = Exclude<FileMessage, "Available" | "Pick">;

function messageId(message: TransferMessage): bigint {
  if ("Begin" in message) return message.Begin.id;
  if ("Totals" in message) return message.Totals.id;
  if ("Entry" in message) return message.Entry.id;
  if ("Chunk" in message) return message.Chunk.id;
  if ("EndEntry" in message) return message.EndEntry.id;
  if ("Finish" in message) return message.Finish.id;
  if ("Ack" in message) return message.Ack.id;
  return message.Error.id;
}

const reasonOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

// The session's transfers on one connection: one sent and one received at
// a time, more to send waiting their turn.
export class FileTransfers {
  readonly #options: TransfersOptions;
  #state: TransfersState = IDLE_TRANSFERS;
  #sender: TransferSender | null = null;
  // Set when the technician stops the transfer being sent.
  #stopped = false;
  readonly #queue: Job[] = [];
  #incoming: IncomingTransfer | null = null;
  // The device's messages, applied one after another.
  #applying: Promise<void> = Promise.resolve();
  // The technician's requests for files, oldest first.
  readonly #picks: { at: number; open: OpenSink }[] = [];
  readonly #ended: bigint[] = [];
  // Drops the device took. It may still be putting their files in place, and
  // say later that it couldn't.
  readonly #drops: bigint[] = [];
  // Such a failure, said again with the outcome of each transfer that was
  // already under way or queued, which would replace it.
  #lateFailure = "";
  // When the received progress was last shown.
  #shown = 0;
  #closed = false;

  constructor(options: TransfersOptions) {
    this.#options = options;
  }

  get state() {
    return this.#state;
  }

  #now() {
    return this.#options.now?.() ?? Date.now();
  }

  #update(change: Partial<TransfersState>) {
    this.#state = { ...this.#state, ...change };
    this.#options.onChange(this.#state);
  }

  #end(id: bigint) {
    if (this.#ended.length === ENDED_KEPT) this.#ended.shift();
    this.#ended.push(id);
  }

  // The files channel opened: tells the Agent this viewer takes transfers.
  opened() {
    if (!this.#closed) this.#options.send("Available");
  }

  // Sends files and folders to `destination` once those before are sent.
  enqueue(entries: SendEntry[], destination: FileDestination): boolean {
    if (this.#closed) return false;
    if (!this.#state.available) {
      this.#update({ status: "Waiting for file-transfer support…" });
      return false;
    }
    if (this.#queue.length >= MAX_QUEUED) {
      this.#update({ status: "Transfer queue is full; try again after completion" });
      return false;
    }
    this.#starting();
    this.#queue.push({ entries, destination });
    this.#update({ queued: this.#queue.length });
    this.#next();
    return true;
  }

  // Asks the Agent to show a file picker on the device and send what is
  // picked there into what `open` opens.
  requestPick(open: OpenSink) {
    if (this.#closed) return;
    if (!this.#state.available) {
      this.#update({ status: "Waiting for file-transfer support…" });
      return;
    }
    const at = this.#now();
    this.#trimPicks(at);
    if (this.#picks.length === MAX_PICKS) this.#picks.shift();
    this.#picks.push({ at, open });
    this.#options.send("Pick");
    this.#update({ awaitingPick: true, status: "Pick the files in the window on the device’s screen" });
  }

  #trimPicks(now: number) {
    while (this.#picks.length && now - this.#picks[0].at >= PEER_PICK_WINDOW_MS) this.#picks.shift();
  }

  // One of the device's file transfer messages.
  receive(message: FileMessage) {
    if (this.#closed || message === "Pick") return;
    if (message === "Available") {
      this.#update({ available: true });
      this.#next();
      return;
    }
    if ("Ack" in message) {
      if (this.#sender?.id === message.Ack.id) this.#sender.acknowledged();
      return;
    }
    if ("Error" in message) {
      this.#peerError(message.Error.id, message.Error.reason);
      return;
    }
    const id = messageId(message);
    // A sender has a window of messages in flight when it learns its
    // transfer failed; answering each would only repeat the error.
    if (this.#ended.includes(id)) return;
    // Only a send on a closed channel throws here, and closing ends the rest.
    this.#applying = this.#applying.then(() => this.#apply(id, message)).catch(() => undefined);
  }

  #peerError(id: bigint, reason: string) {
    if (id === PEER_PICK_ID) {
      this.#picks.shift();
      this.#update({ awaitingPick: this.#picks.length > 0, status: `No files received: ${reason}` });
      return;
    }
    if (this.#sender?.id === id) {
      this.#sender.refused(reason);
      return;
    }
    const incoming = this.#incoming;
    if (incoming?.id === id) {
      this.#incoming = null;
      this.#end(id);
      void incoming.abort();
      this.#update({ receiving: null, status: `Transfer failed: ${reason}` });
      return;
    }
    const drop = this.#drops.indexOf(id);
    if (drop < 0) return;
    this.#drops.splice(drop, 1);
    this.#lateFailure = `Files dropped earlier were not saved: ${reason}`;
    this.#update({ status: this.#lateFailure });
  }

  // How a transfer ended, with the failure of an earlier drop that arrived
  // since transfers last began.
  #outcome(status: string): string {
    return this.#lateFailure ? `${status}. ${this.#lateFailure}` : status;
  }

  // A transfer begins. After a quiet time, what was said before has been seen.
  #starting() {
    if (!this.#sender && !this.#incoming && this.#queue.length === 0) this.#lateFailure = "";
  }

  async #apply(id: bigint, message: TransferMessage) {
    if (this.#closed || this.#ended.includes(id)) return;
    try {
      if ("Begin" in message) {
        await this.#begin(id, message.Begin.destination);
      } else if ("Finish" in message) {
        const placed = await this.#active(id).finish();
        this.#incoming = null;
        this.#end(id);
        this.#update({ receiving: null, status: this.#outcome(placed) });
      } else {
        const incoming = this.#active(id);
        await incoming.accept(message);
        const now = this.#now();
        if (!("Chunk" in message) || now - this.#shown >= PROGRESS_INTERVAL_MS) {
          this.#shown = now;
          this.#update({ receiving: { ...incoming.progress } });
        }
      }
      if (!this.#closed) this.#options.send({ Ack: { id } });
    } catch (error) {
      const incoming = this.#incoming;
      const receiving = incoming?.id === id;
      if (receiving) {
        this.#incoming = null;
        await incoming.abort();
      }
      this.#end(id);
      if (this.#closed) return;
      const reason = reasonOf(error);
      this.#options.send({ Error: { id, reason } });
      const status = !(error instanceof Refusal) ? `Transfer failed: ${reason}`
        : error.notice === null ? reason
        : error.notice || this.#state.status;
      this.#update({ receiving: receiving ? null : this.#state.receiving, status });
    }
  }

  #active(id: bigint): IncomingTransfer {
    const incoming = this.#incoming;
    if (!incoming) throw new Error("transfer has not started");
    if (incoming.id !== id) throw new Error("transfer ID mismatch");
    return incoming;
  }

  // Admits the device's new transfer, or refuses it.
  async #begin(id: bigint, destination: FileDestination) {
    if (this.#incoming) {
      if (destination === "Documents") this.#picks.shift();
      throw new Refusal("Another transfer is in progress");
    }
    if (destination === "Clipboard") {
      // The device offers each copy of files; with clipboard sync off, that
      // is no news to the technician.
      if (!this.#options.clipboardSync()) throw new Refusal("Clipboard file transfers are disabled", "");
      throw new Refusal(
        "The technician's browser can't put files on its clipboard; the technician can use Receive files",
        "Files copied on the remote device were not fetched: a browser can’t put files on your clipboard. Use Receive files to get them",
      );
    }
    if (destination !== "Documents") throw new Refusal("The viewer does not accept pasted or dropped files");
    this.#trimPicks(this.#now());
    const pick = this.#picks.shift();
    if (!pick) throw new Refusal("Files are accepted only after you choose Receive files");
    this.#update({ awaitingPick: this.#picks.length > 0 });
    this.#starting();
    this.#incoming = new IncomingTransfer(id, await pick.open());
    this.#update({ receiving: { ...START }, status: "Receiving files…" });
  }

  #next() {
    if (this.#sender || this.#closed || !this.#state.available) return;
    const job = this.#queue.shift();
    if (!job) return;
    const sender = new TransferSender(transferId(this.#now()), job.entries, job.destination, (message) => this.#options.send(message), (progress) => {
      if (this.#sender === sender) this.#update({ sending: progress });
    });
    const what = describeEntries(job.entries);
    this.#sender = sender;
    this.#stopped = false;
    this.#update({
      sending: { ...START, totalBytes: totalBytes(job.entries), totalEntries: job.entries.length },
      queued: this.#queue.length,
      status: `Sending ${what}…`,
    });
    sender.run().then(
      () => {
        if (typeof job.destination === "object" && "Drop" in job.destination) {
          if (this.#drops.length === DROPS_KEPT) this.#drops.shift();
          this.#drops.push(sender.id);
        }
        this.#sent(sender, `Sent ${what}`);
      },
      (error: unknown) => {
        const reason = reasonOf(error);
        // Tells the device why the transfer ended, unless it ended it.
        if (!sender.refusedByPeer && !this.#closed) this.#options.send({ Error: { id: sender.id, reason } });
        this.#sent(sender, this.#stopped ? "Transfer stopped" : `Transfer failed: ${reason}`);
      },
    );
  }

  #sent(sender: TransferSender, status: string) {
    if (this.#sender !== sender) return;
    this.#sender = null;
    this.#end(sender.id);
    this.#update({ sending: null, status: this.#outcome(status) });
    this.#next();
  }

  // Stops the transfer being sent; those queued go on.
  stopSending() {
    if (!this.#sender) return;
    this.#stopped = true;
    this.#sender.fail(new Error("The technician stopped the transfer"));
  }

  // The connection is gone: every transfer on it ends.
  close(reason: string) {
    if (this.#closed) return;
    this.#closed = true;
    const busy = this.#sender !== null || this.#incoming !== null || this.#queue.length > 0;
    this.#sender?.fail(new Error(reason));
    this.#sender = null;
    this.#queue.length = 0;
    this.#picks.length = 0;
    const incoming = this.#incoming;
    this.#incoming = null;
    if (incoming) void incoming.abort();
    this.#update({ available: false, sending: null, receiving: null, queued: 0, awaitingPick: false, status: busy ? `Transfer failed: ${reason}` : "" });
  }
}
