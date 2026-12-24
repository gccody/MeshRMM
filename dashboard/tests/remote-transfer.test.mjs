import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import {
  ACK_TIMEOUT_MS,
  FILE_CHUNK_BYTES,
  FileTransfers,
  IncomingTransfer,
  PEER_PICK_ID,
  PEER_PICK_WINDOW_MS,
  SEND_WINDOW,
  TransferSender,
  describeEntries,
  limitProblem,
  pathProblem,
  progressPercent,
  progressText,
  sendEntries,
  transferId,
} from "../features/remote/transfer.ts";
import { folderSink } from "../features/remote/save.ts";

const bytes = (text) => new TextEncoder().encode(text);
const sha256 = (data) => new Uint8Array(createHash("sha256").update(data).digest());
const tick = () => new Promise((resolve) => setImmediate(resolve));
async function settle(times = 8) {
  for (let index = 0; index < times; index += 1) await tick();
}

test("paths that Windows or macOS can't create are refused", () => {
  assert.equal(pathProblem("Photos/2026/beach.jpg"), null);
  assert.equal(pathProblem("COMA.txt"), null);
  assert.equal(pathProblem(""), "invalid path length");
  assert.equal(pathProblem("a/../b"), "“..” is not a valid file name");
  assert.equal(pathProblem("a//b"), "“” is not a valid file name");
  assert.equal(pathProblem("report."), "“report.” is not a valid file name");
  assert.equal(pathProblem("trailing "), "“trailing ” is not a valid file name");
  assert.equal(pathProblem("what?.txt"), "“what?.txt” is not a valid file name");
  assert.equal(pathProblem("tab\there"), "“tab\there” is not a valid file name");
  assert.equal(pathProblem("x".repeat(256)), `“${"x".repeat(256)}” is not a valid file name`);
  assert.equal(pathProblem("docs/CON.txt"), "“CON.txt” is a reserved Windows file name");
  assert.equal(pathProblem("lpt1"), "“lpt1” is a reserved Windows file name");
  assert.equal(pathProblem("COM¹"), "“COM¹” is a reserved Windows file name");
});

test("the clipboard and transfers have limits of their own", () => {
  assert.equal(limitProblem("Documents", 64 * 1024 ** 3), null);
  assert.equal(limitProblem("Documents", 64 * 1024 ** 3 + 1), "Files total 64.0 GiB, over the 64.0 GiB transfer limit");
  assert.equal(limitProblem({ ClipboardPaste: { display_id: 1 } }, 512 * 1024 ** 2), null);
  assert.equal(limitProblem("Clipboard", 600 * 1024 ** 2), "Copied files total 600 MiB, over the 512 MiB clipboard limit; use Send files instead");
});

test("transfer ids are nanoseconds that never repeat", () => {
  const first = transferId(4_000_000_000_000);
  const second = transferId(4_000_000_000_000);
  assert.equal(first, 4_000_000_000_000n * 1_000_000n);
  assert.equal(second, first + 1n);
});

test("progress is by bytes, or by items when there are none", () => {
  const progress = { bytes: 3 * 1024 ** 2, totalBytes: 12 * 1024 ** 2, entries: 2, totalEntries: 5, name: "a" };
  assert.equal(progressPercent(progress), 25);
  assert.equal(progressText(progress), "25% — 3.0 of 12.0 MiB · 2/5 items");
  assert.equal(progressPercent({ ...progress, bytes: 0, totalBytes: 0 }), 40);
});

test("each folder is sent once, before what it holds", () => {
  const file = (text) => new Blob([text]);
  const entries = sendEntries([{ relative: "Photos/2026/beach.jpg", file: file("abc") }, { relative: "notes.txt", file: file("") }], ["Photos/empty", "Photos"]);
  assert.deepEqual(
    entries.map((entry) => [entry.path, entry.size]),
    [["Photos", null], ["Photos/2026", null], ["Photos/empty", null], ["Photos/2026/beach.jpg", 3], ["notes.txt", 0]],
  );
  assert.equal(describeEntries(entries), "2 items");
  assert.equal(describeEntries(sendEntries([{ relative: "one.txt", file: file("1") }])), "“one.txt”");
  assert.throws(() => sendEntries([]), /Nothing was chosen/);
  assert.throws(() => sendEntries([{ relative: "a.txt", file: file("") }, { relative: "a.txt", file: file("") }]), /“a.txt” was chosen twice/);
  assert.throws(() => sendEntries([{ relative: "Photos", file: file("") }], ["Photos"]), /“Photos” was chosen twice/);
  assert.throws(() => sendEntries([{ relative: "bad|name.txt", file: file("") }]), /“bad\|name.txt” is not a valid file name/);
});

// Runs `sender` against a device that acknowledges whatever arrived each
// time the sender stops to wait, and returns what it sent in those batches.
async function drive(sender, sent) {
  const batches = [];
  let finished = false;
  let failure = null;
  const run = sender.run().then(() => { finished = true; }, (error) => { failure = error; finished = true; });
  let seen = 0;
  while (!finished) {
    await tick();
    if (sent.length > seen) {
      batches.push(sent.slice(seen));
      for (; seen < sent.length; seen += 1) sender.acknowledged();
    }
  }
  await run;
  if (failure) throw failure;
  return batches;
}

test("a sender keeps a window of messages in flight and waits for Begin, Totals and Finish", async () => {
  const data = Uint8Array.from({ length: FILE_CHUNK_BYTES * 40 + 5 }, (_, index) => (index * 7) & 0xff);
  const entries = sendEntries([{ relative: "dir/big.bin", file: new Blob([data]) }, { relative: "empty.txt", file: new Blob([]) }]);
  const sent = [];
  const progress = [];
  const sender = new TransferSender(42n, entries, "Documents", (message) => sent.push(message), (update) => progress.push(update));
  const batches = await drive(sender, sent);

  assert.deepEqual(batches[0], [{ Begin: { id: 42n, destination: "Documents" } }]);
  assert.deepEqual(batches[1], [{ Totals: { id: 42n, bytes: data.length, entries: 3 } }]);
  assert.ok(batches.every((batch) => batch.length <= SEND_WINDOW), "never more than the window unacknowledged");
  assert.ok(batches.some((batch) => batch.length === SEND_WINDOW), "the window fills");
  assert.deepEqual(sent.at(-1), { Finish: { id: 42n } });

  const kinds = sent.map((message) => Object.keys(message)[0]);
  assert.deepEqual(kinds.slice(0, 4), ["Begin", "Totals", "Entry", "Entry"]);
  assert.deepEqual(sent[2], { Entry: { id: 42n, path: "dir", size: null } });
  assert.deepEqual(sent[3], { Entry: { id: 42n, path: "dir/big.bin", size: data.length } });
  const chunks = sent.filter((message) => "Chunk" in message).map((message) => message.Chunk.data);
  assert.equal(chunks.length, 41);
  assert.ok(chunks.every((chunk) => chunk.length <= FILE_CHUNK_BYTES));
  assert.deepEqual(Buffer.concat(chunks), Buffer.from(data));
  const ends = sent.filter((message) => "EndEntry" in message).map((message) => message.EndEntry.sha256);
  assert.deepEqual(ends, [sha256(data), sha256(new Uint8Array())]);
  assert.deepEqual(sent.at(-3), { Entry: { id: 42n, path: "empty.txt", size: 0 } });
  assert.deepEqual(progress.at(-1), { bytes: data.length, totalBytes: data.length, entries: 3, totalEntries: 3, name: "empty.txt" });
});

test("a sender stops when the device refuses, stops answering, or the files are too large", async (context) => {
  const entries = sendEntries([{ relative: "a.txt", file: new Blob(["a"]) }]);
  const refused = new TransferSender(1n, entries, "Documents", () => {}, () => {});
  const running = refused.run();
  refused.refused("Disk full");
  await assert.rejects(running, { message: "the device refused the files: Disk full" });
  assert.equal(refused.refusedByPeer, true);

  context.mock.timers.enable({ apis: ["setTimeout"] });
  const silent = new TransferSender(2n, entries, "Documents", () => {}, () => {});
  const waiting = silent.run();
  context.mock.timers.tick(ACK_TIMEOUT_MS);
  await assert.rejects(waiting, { message: "the device stopped answering" });
  context.mock.timers.reset();

  const huge = [{ path: "huge.bin", size: 600 * 1024 ** 2, data: new Blob([]) }];
  const sent = [];
  await assert.rejects(new TransferSender(3n, huge, "Clipboard", (message) => sent.push(message), () => {}).run(), /over the 512 MiB clipboard limit/);
  assert.deepEqual(sent, []);
});

// Where received files go, kept in memory.
function memorySink() {
  const sink = {
    reserved: null,
    folders: [],
    files: new Map(),
    finished: false,
    aborted: false,
    async reserve(total) {
      sink.reserved = total;
    },
    async folder(path) {
      sink.folders.push(path);
    },
    async file(path) {
      const parts = [];
      sink.files.set(path, parts);
      return {
        async write(data) {
          parts.push(Buffer.from(data));
        },
        async close() {},
        async abort() {
          sink.files.delete(path);
        },
      };
    },
    async finish() {
      sink.finished = true;
      return `Saved ${sink.files.size} files`;
    },
    async abort() {
      sink.aborted = true;
    },
  };
  return sink;
}

// The messages that carry `files`, by path, after Begin.
function transferMessages(id, files) {
  const messages = [];
  const totalBytes = Object.values(files).reduce((sum, data) => sum + (data?.length ?? 0), 0);
  messages.push({ Totals: { id, bytes: totalBytes, entries: Object.keys(files).length } });
  for (const [path, data] of Object.entries(files)) {
    messages.push({ Entry: { id, path, size: data === null ? null : data.length } });
    if (data === null) continue;
    for (let at = 0; at < data.length; at += FILE_CHUNK_BYTES) messages.push({ Chunk: { id, data: data.subarray(at, at + FILE_CHUNK_BYTES) } });
    messages.push({ EndEntry: { id, sha256: sha256(data) } });
  }
  messages.push({ Finish: { id } });
  return messages;
}

test("a received transfer is checked as the native viewer checks it", async () => {
  const sink = memorySink();
  const incoming = new IncomingTransfer(7n, sink);
  const files = { Reports: null, "Reports/q1.txt": bytes("first quarter"), "Reports/big.bin": new Uint8Array(FILE_CHUNK_BYTES + 1).fill(9) };
  const messages = transferMessages(7n, files);
  for (const message of messages.slice(0, -1)) await incoming.accept(message);
  assert.equal(await incoming.finish(), "Saved 2 files");
  assert.equal(sink.reserved, 13 + FILE_CHUNK_BYTES + 1);
  assert.deepEqual(sink.folders, ["Reports"]);
  assert.equal(Buffer.concat(sink.files.get("Reports/q1.txt")).toString(), "first quarter");
  assert.equal(Buffer.concat(sink.files.get("Reports/big.bin")).length, FILE_CHUNK_BYTES + 1);
  assert.deepEqual(incoming.progress, { bytes: 13 + FILE_CHUNK_BYTES + 1, totalBytes: 13 + FILE_CHUNK_BYTES + 1, entries: 3, totalEntries: 3, name: "Reports/big.bin" });

  const refuse = async (sequence, message) => {
    const transfer = new IncomingTransfer(8n, memorySink());
    const last = sequence.pop();
    for (const step of sequence) await transfer.accept(step);
    await assert.rejects(transfer.accept(last), { message });
  };
  const totals = (bytesTotal, entries) => ({ Totals: { id: 8n, bytes: bytesTotal, entries } });
  const entry = (path, size) => ({ Entry: { id: 8n, path, size } });
  const chunk = (data) => ({ Chunk: { id: 8n, data } });
  await refuse([entry("a", 1)], "transfer totals are missing");
  await refuse([totals(1, 0)], "invalid transfer totals");
  await refuse([totals(1, 1), totals(1, 1)], "invalid transfer totals");
  await refuse([totals(1, 1), chunk(bytes("a"))], "no open file");
  await refuse([totals(1, 1), entry("dir/a", 1)], "parent directory missing");
  await refuse([totals(0, 1), entry("a", null), entry("b", null)], "more entries than announced");
  await refuse([totals(0, 2), entry("a", null), entry("a", null)], "“a” arrived twice");
  await refuse([totals(1, 1), entry("a", 2)], "files are larger than announced");
  await refuse([totals(2, 2), entry("a", 1), entry("b", 1)], "previous file is unfinished");
  await refuse([totals(1, 1), entry("a", 1), chunk(bytes("ab"))], "file exceeds declared size");
  await refuse([totals(1, 1), entry("a", 1), chunk(new Uint8Array())], "invalid chunk size");
  await refuse([totals(1, 1), entry("a", 1), chunk(bytes("a")), { EndEntry: { id: 8n, sha256: sha256(bytes("b")) } }], "file checksum or size mismatch");
  await refuse([totals(1, 1), entry("con", 1)], "“con” is a reserved Windows file name");
  await refuse([totals(65 * 1024 ** 3, 1)], "Files total 65.0 GiB, over the 64.0 GiB transfer limit");

  const unfinished = new IncomingTransfer(9n, memorySink());
  await unfinished.accept(totals(1, 1));
  await assert.rejects(unfinished.finish(), { message: "incomplete transfer" });
});

// A folder on a disk that ignores case, as the File System Access API shows
// it: "a.txt" opens "A.txt", and a folder isn't a file.
function caseBlindFolder(name) {
  const entries = new Map();
  return {
    kind: "directory",
    name,
    entries,
    async getDirectoryHandle(child, options = {}) {
      const entry = entries.get(child.toLowerCase());
      if (entry && entry.kind !== "directory") throw new DOMException("not a folder", "TypeMismatchError");
      if (entry) return entry.handle;
      if (!options.create) throw new DOMException("absent", "NotFoundError");
      const handle = caseBlindFolder(child);
      entries.set(child.toLowerCase(), { name: child, kind: "directory", handle });
      return handle;
    },
    async getFileHandle(child, options = {}) {
      let entry = entries.get(child.toLowerCase());
      if (entry && entry.kind !== "file") throw new DOMException("not a file", "TypeMismatchError");
      if (!entry) {
        if (!options.create) throw new DOMException("absent", "NotFoundError");
        entry = { name: child, kind: "file", text: "" };
        entries.set(child.toLowerCase(), entry);
      }
      const file = entry;
      return {
        async createWritable() {
          const parts = [];
          return {
            async write(data) {
              parts.push(Buffer.from(data));
            },
            async close() {
              file.text = Buffer.concat(parts).toString();
            },
            async abort() {},
          };
        },
      };
    },
    async removeEntry(child) {
      entries.delete(child.toLowerCase());
    },
  };
}

// What `folder` holds, by path as saved: a folder's path ends in "/".
function savedIn(folder, prefix = "") {
  const saved = {};
  for (const entry of folder.entries.values()) {
    if (entry.kind === "file") {
      saved[prefix + entry.name] = entry.text;
    } else {
      saved[`${prefix}${entry.name}/`] = null;
      Object.assign(saved, savedIn(entry.handle, `${prefix}${entry.name}/`));
    }
  }
  return saved;
}

test("received names that differ only in case are all kept on a disk that ignores case", async () => {
  const downloads = caseBlindFolder("Downloads");
  await downloads.getDirectoryHandle("Docs", { create: true });
  const incoming = new IncomingTransfer(7n, folderSink(downloads));
  const files = {
    docs: null,
    "docs/A.txt": bytes("upper"),
    "docs/a.txt": bytes("lower"),
    "docs/Sub": null,
    "docs/sub": null,
    "docs/Sub/one.txt": bytes("one"),
    "docs/sub/two.txt": bytes("two"),
  };
  for (const message of transferMessages(7n, files).slice(0, -1)) await incoming.accept(message);
  assert.equal(await incoming.finish(), "Saved “docs (2)” in “Downloads”");
  assert.deepEqual(savedIn(downloads), {
    "Docs/": null,
    "docs (2)/": null,
    "docs (2)/A.txt": "upper",
    "docs (2)/a (2).txt": "lower",
    "docs (2)/Sub/": null,
    "docs (2)/Sub/one.txt": "one",
    "docs (2)/sub (2)/": null,
    "docs (2)/sub (2)/two.txt": "two",
  });
});

// A session's transfers with a device that sends `messages` and a clock
// the test moves.
function transfers({ clipboardSync = true } = {}) {
  const clock = { now: 1_000_000 };
  const sent = [];
  const states = [];
  const manager = new FileTransfers({
    send: (message) => sent.push(message),
    clipboardSync: () => clipboardSync,
    onChange: (state) => states.push(state),
    now: () => clock.now,
  });
  return { manager, sent, states, clock };
}

test("files from the device are taken only into Documents, after Receive files", async () => {
  const { manager, sent, clock } = transfers();
  manager.receive("Available");
  assert.equal(manager.state.available, true);

  // Unasked, refused.
  manager.receive({ Begin: { id: 10n, destination: "Documents" } });
  await settle();
  assert.deepEqual(sent, [{ Error: { id: 10n, reason: "Files are accepted only after you choose Receive files" } }]);
  assert.equal(manager.state.status, "Files are accepted only after you choose Receive files");
  // The rest of a refused transfer is ignored.
  manager.receive({ Totals: { id: 10n, bytes: 1, entries: 1 } });
  await settle();
  assert.equal(sent.length, 1);

  // Pasted or dropped files are never taken.
  manager.receive({ Begin: { id: 11n, destination: { Drop: { display_id: 1, x: 0.5, y: 0.5 } } } });
  await settle();
  assert.deepEqual(sent.at(-1), { Error: { id: 11n, reason: "The viewer does not accept pasted or dropped files" } });

  // Asked for, then received.
  const sink = memorySink();
  manager.requestPick(async () => sink);
  assert.equal(sent.at(-1), "Pick");
  assert.equal(manager.state.awaitingPick, true);
  sent.length = 0;
  const files = { "photo.jpg": bytes("jpeg") };
  manager.receive({ Begin: { id: 12n, destination: "Documents" } });
  for (const message of transferMessages(12n, files)) manager.receive(message);
  await settle(20);
  assert.ok(sent.every((message) => "Ack" in message && message.Ack.id === 12n));
  assert.equal(sent.length, 6);
  assert.equal(sink.finished, true);
  assert.deepEqual(manager.state, { available: true, sending: null, receiving: null, queued: 0, status: "Saved 1 files", awaitingPick: false });

  // A request goes stale after a while.
  manager.requestPick(async () => memorySink());
  clock.now += PEER_PICK_WINDOW_MS;
  sent.length = 0;
  manager.receive({ Begin: { id: 13n, destination: "Documents" } });
  await settle();
  assert.deepEqual(sent, [{ Error: { id: 13n, reason: "Files are accepted only after you choose Receive files" } }]);

  // The device's user picked nothing.
  manager.requestPick(async () => memorySink());
  manager.receive({ Error: { id: PEER_PICK_ID, reason: "The picker was closed" } });
  assert.equal(manager.state.status, "No files received: The picker was closed");
  assert.equal(manager.state.awaitingPick, false);
});

test("files the device copies aren't fetched, and say so only while the clipboard syncs", async () => {
  const synced = transfers();
  synced.manager.receive("Available");
  synced.manager.receive({ Begin: { id: 20n, destination: "Clipboard" } });
  await settle();
  assert.deepEqual(synced.sent, [{ Error: { id: 20n, reason: "The technician's browser can't put files on its clipboard; the technician can use Receive files" } }]);
  assert.equal(synced.manager.state.status, "Files copied on the remote device were not fetched: a browser can’t put files on your clipboard. Use Receive files to get them");

  const quiet = transfers({ clipboardSync: false });
  quiet.manager.receive("Available");
  quiet.manager.receive({ Begin: { id: 21n, destination: "Clipboard" } });
  await settle();
  assert.deepEqual(quiet.sent, [{ Error: { id: 21n, reason: "Clipboard file transfers are disabled" } }]);
  assert.equal(quiet.manager.state.status, "");
});

test("a drop that fails after the device took it is reported", async () => {
  const { manager, sent } = transfers();
  manager.receive("Available");
  const drop = { Drop: { display_id: 1, x: 0, y: 0 } };
  const send = (destination) => manager.enqueue(sendEntries([{ relative: "a.txt", file: new Blob(["a"]) }]), destination);
  // Acknowledges the transfer being sent until it ends.
  const accept = async (id) => {
    for (let index = 0; index < 20 && Object.values(sent.at(-1))[0].id === id; index += 1) {
      manager.receive({ Ack: { id } });
      await settle(2);
    }
  };
  const fail = (id) => manager.receive({ Error: { id, reason: "the disk is full" } });
  const drops = [];
  for (let index = 0; index < 2; index += 1) {
    send(drop);
    drops.push(sent.at(-1).Begin.id);
    await accept(drops[index]);
    assert.equal(manager.state.status, "Sent “a.txt”");
  }
  fail(drops[0]);
  assert.equal(manager.state.status, "Files dropped earlier were not saved: the disk is full");

  // Transfers under way and queued don't hide it.
  send("Documents");
  const first = sent.at(-1).Begin.id;
  send("Documents");
  fail(drops[1]);
  await accept(first);
  const second = sent.at(-1).Begin.id;
  assert.notEqual(second, first);
  await accept(second);
  assert.equal(manager.state.status, "Sent “a.txt”. Files dropped earlier were not saved: the disk is full");
  // Later ones are news again.
  send("Documents");
  await accept(sent.at(-1).Begin.id);
  assert.equal(manager.state.status, "Sent “a.txt”");
});

test("sends wait for the device, queue behind each other, and can be stopped", async () => {
  const { manager, sent } = transfers();
  const entries = () => sendEntries([{ relative: "a.txt", file: new Blob(["a"]) }]);
  assert.equal(manager.enqueue(entries(), "Documents"), false);
  assert.equal(manager.state.status, "Waiting for file-transfer support…");

  manager.receive("Available");
  assert.equal(manager.enqueue(entries(), "Documents"), true);
  assert.equal(manager.enqueue(entries(), "Documents"), true);
  assert.equal(manager.state.queued, 1);
  assert.equal(manager.state.status, "Sending “a.txt”…");
  const first = sent[0].Begin.id;
  assert.deepEqual(sent, [{ Begin: { id: first, destination: "Documents" } }]);

  manager.stopSending();
  await settle();
  assert.deepEqual(sent[1], { Error: { id: first, reason: "The technician stopped the transfer" } });
  // The next one starts.
  const second = sent[2].Begin.id;
  assert.ok(second > first);
  assert.equal(manager.state.queued, 0);

  // The device refuses it: no error goes back.
  manager.receive({ Error: { id: second, reason: "No space left" } });
  await settle();
  assert.equal(sent.length, 3);
  assert.equal(manager.state.status, "Transfer failed: the device refused the files: No space left");

  // A whole transfer, acknowledged as the device takes it.
  manager.enqueue(entries(), "Documents");
  for (let index = 0; index < 20 && manager.state.sending; index += 1) {
    const last = sent.at(-1);
    const id = Object.values(last)[0].id;
    manager.receive({ Ack: { id } });
    await settle(2);
  }
  assert.equal(manager.state.status, "Sent “a.txt”");
  assert.deepEqual(sent.slice(3).map((message) => Object.keys(message)[0]), ["Begin", "Totals", "Entry", "Chunk", "EndEntry", "Finish"]);

  manager.close("the session ended");
  assert.equal(manager.enqueue(entries(), "Documents"), false);
  assert.equal(manager.state.available, false);
});
