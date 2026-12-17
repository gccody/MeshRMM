import assert from "node:assert/strict";
import test from "node:test";
import { RequestError } from "../lib/http.ts";
import { createFolder, finishUpload, sendUpload } from "../features/files/files-api.ts";
import { BUSY_RETRIES, Uploader, makeEmptyFolders } from "../features/files/uploads.ts";

const SHA256 = "ab".repeat(32);

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((fulfil, fail) => {
    resolve = fulfil;
    reject = fail;
  });
  return { promise, resolve, reject };
}

const view = (id, received) => ({ id, device_id: "device", path: "/srv/report.pdf", size: 10, received });

// A server that records what it's asked and answers as `answers` say, by
// default as one that takes the whole upload.
function server(answers = {}) {
  const calls = [];
  const api = {
    create: (item) => {
      calls.push(["create", item.overwrite]);
      return answers.create ? answers.create(item) : Promise.resolve(view("u1", 0));
    },
    status: (id) => {
      calls.push(["status", id]);
      return answers.status ? answers.status(id) : Promise.resolve(view(id, 0));
    },
    send: (id, offset, body, onProgress, signal) => {
      calls.push(["send", id, offset]);
      return answers.send ? answers.send(signal) : Promise.resolve(view(id, offset + body.size));
    },
    finish: (id, sha256, overwrite) => {
      calls.push(["finish", id, sha256, overwrite]);
      return answers.finish ? answers.finish() : Promise.resolve({});
    },
    cancel: (id) => {
      calls.push(["cancel", id]);
      return Promise.resolve();
    },
  };
  return { api, calls };
}

// An uploader of one ten-byte file, with timers the test runs.
function uploads(api, { hash = () => Promise.resolve(SHA256), connected = true } = {}) {
  let shown = {
    kind: "upload",
    key: 1,
    name: "report.pdf",
    path: "/srv/report.pdf",
    folder: "/srv",
    size: 10,
    account: "system",
    overwrite: false,
    state: "queued",
    sent: 0,
    hashed: 0,
    startedAt: 0,
  };
  const states = [];
  const timers = [];
  const landed = [];
  const uploader = new Uploader({
    api: () => api,
    hash: async (file, onProgress) => {
      const digest = await hash();
      onProgress(file.size);
      return digest;
    },
    update: (key, change) => {
      assert.equal(key, 1);
      shown = { ...shown, ...change };
      if (change.state) states.push(change.state);
    },
    connected: () => connected,
    landed: (folder) => landed.push(folder),
    now: () => 0,
    setTimer: (run, ms) => {
      const timer = { run, ms, cleared: false };
      timers.push(timer);
      return timer;
    },
    clearTimer: (timer) => {
      timer.cleared = true;
    },
  });
  uploader.add(1, new File([new Uint8Array(10)], "report.pdf"));
  return { uploader, item: () => shown, states, timers, landed };
}

test("an upload cancelled while the device makes it goes no further, and the device's copy is removed", async () => {
  const created = deferred();
  const { api, calls } = server({ create: () => created.promise });
  const { uploader, item, states } = uploads(api);
  const running = uploader.run(item());
  uploader.cancel(1);
  assert.equal(item().state, "cancelled");
  created.resolve(view("u1", 0));
  await running;
  assert.deepEqual(calls, [["create", false], ["cancel", "u1"]]);
  assert.equal(item().state, "cancelled");
  assert.ok(!states.includes("done"), states.join());
  // Started again by mistake, it still doesn't go.
  await uploader.run(item());
  assert.equal(calls.length, 2);
});

test("an upload cancelled while it sends or the browser checks it is never finished", async () => {
  // While a piece is on its way: the request stops.
  const { api, calls } = server({
    send: (signal) =>
      new Promise((_, reject) => signal.addEventListener("abort", () => reject(new DOMException("stopped", "AbortError")))),
  });
  let { uploader, item } = uploads(api);
  let running = uploader.run(item());
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(calls.at(-1), ["send", "u1", 0]);
  uploader.cancel(1);
  await running;
  assert.deepEqual(calls.map(([call]) => call), ["create", "send", "cancel"]);
  assert.equal(item().state, "cancelled");

  // While the browser hashes it, after every byte was sent.
  const hashed = deferred();
  const second = server();
  ({ uploader, item } = uploads(second.api, { hash: () => hashed.promise }));
  running = uploader.run(item());
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(item().state, "verifying");
  uploader.cancel(1);
  hashed.resolve(SHA256);
  await running;
  assert.deepEqual(second.calls.map(([call]) => call), ["create", "send", "cancel"]);
  assert.equal(item().state, "cancelled");
});

test("a send that was stopped before it began sends nothing", async () => {
  // Node has no XMLHttpRequest: making one would fail differently.
  await assert.rejects(sendUpload("u1", 0, new Blob(["x"]), () => {}, AbortSignal.abort()), { name: "AbortError" });
});

test("once the device is putting an upload in place, cancelling changes nothing", async () => {
  const finished = deferred();
  const { api, calls } = server({ finish: () => finished.promise });
  const { uploader, item, landed } = uploads(api);
  const running = uploader.run(item());
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(item().state, "finishing");
  uploader.cancel(1);
  assert.equal(item().state, "finishing");
  finished.resolve({});
  await running;
  assert.equal(item().state, "done");
  assert.equal(item().sha256, SHA256);
  assert.deepEqual(landed, ["/srv"]);
  assert.ok(!calls.some(([call]) => call === "cancel"));
});

test("a full waiting list pauses an upload instead of asking again and again", async () => {
  const { api, calls } = server({
    create: () => Promise.reject(new RequestError("You have 200 downloads and uploads waiting; finish or cancel some first.", 429, "too_many_waiting")),
  });
  const { uploader, item, timers } = uploads(api);
  await uploader.run(item());
  assert.equal(item().state, "paused");
  assert.equal(item().error, "You have 200 downloads and uploads waiting; finish or cancel some first.");
  assert.deepEqual(calls, [["create", false]]);
  assert.equal(timers.length, 0, "nothing tries again by itself");
});

test("an upload that other transfers hold up waits longer each time, then pauses", async () => {
  const busy = () => Promise.reject(new RequestError("The device is already transferring 4 files; try again when one finishes.", 429, "too_many_transfers"));
  const { api, calls } = server({ send: busy });
  const { uploader, item, timers } = uploads(api);
  const waits = [];
  for (let attempt = 0; attempt <= BUSY_RETRIES; attempt += 1) {
    await uploader.run(item());
    if (item().state !== "waiting") break;
    const timer = timers.at(-1);
    waits.push(timer.ms);
    timer.run();
    assert.equal(item().state, "queued");
  }
  assert.deepEqual(waits, [2000, 4000, 8000, 16000, 32000, 60000, 60000, 60000]);
  assert.equal(item().state, "paused");
  assert.equal(item().error, "The device is already transferring 4 files; try again when one finishes.");
  assert.equal(calls.filter(([call]) => call === "create").length, 1, "the same upload each time");

  // Resuming gives it its waits again; cancelling one stops its timer.
  uploader.resume(1);
  await uploader.run(item());
  assert.equal(item().state, "waiting");
  const timer = timers.at(-1);
  assert.equal(timer.ms, 2000);
  uploader.cancel(1);
  assert.equal(timer.cleared, true);
  timer.run();
  assert.equal(item().state, "cancelled");
  assert.deepEqual(calls.at(-1), ["cancel", "u1"]);
});

test("replacing a file that came to the path during the upload finishes it with overwrite", async () => {
  let conflict = true;
  const { api, calls } = server({
    status: (id) => Promise.resolve(view(id, 10)),
    finish: () => (conflict ? Promise.reject(new RequestError("/srv/report.pdf already exists.", 409, "already_exists")) : Promise.resolve({})),
  });
  const { uploader, item } = uploads(api);
  await uploader.run(item());
  assert.equal(item().state, "conflict");
  conflict = false;
  uploader.replace(1);
  assert.equal(item().state, "queued");
  assert.equal(item().overwrite, true);
  await uploader.run(item());
  assert.equal(item().state, "done");
  assert.deepEqual(calls, [
    ["create", false],
    ["send", "u1", 0],
    ["finish", "u1", SHA256, false],
    ["status", "u1"],
    ["finish", "u1", SHA256, true],
  ]);
});

test("finishing an upload says whether it may replace a file", async () => {
  const bodies = [];
  const fetch = async (path, init) => {
    bodies.push([path, JSON.parse(init.body)]);
    return Response.json({ path: "/srv/report.pdf", entry: { name: "report.pdf", kind: "file" } });
  };
  await finishUpload(fetch, "u1", SHA256, true);
  assert.deepEqual(bodies, [["/v1/file-uploads/u1/finish", { sha256: SHA256, overwrite: true }]]);
});

test("empty folders are made with the folders above them, and those that can't be say why", async () => {
  const picked = { files: [], folders: ["top", "top/empty", "top/empty/deeper", "other"] };
  const made = [];
  const problems = await makeEmptyFolders(picked, async (relative) => {
    made.push(relative);
    if (relative === "other") throw new RequestError("/dest/other is a file, not a folder.", 409, "not_a_directory");
  });
  assert.deepEqual(made, ["top/empty/deeper", "other"]);
  assert.deepEqual(problems, ["/dest/other is a file, not a folder."]);

  const bodies = [];
  const fetch = async (path, init) => {
    bodies.push([path, JSON.parse(init.body)]);
    return Response.json({ path: "/dest/top/empty/deeper", entry: { name: "deeper", kind: "directory" } }, { status: 201 });
  };
  await createFolder(fetch, "device", "system", "/dest/top/empty/deeper", true);
  assert.deepEqual(bodies, [["/v1/agents/device/files/folders", { path: "/dest/top/empty/deeper", parents: true, run_as: "system" }]]);
});
