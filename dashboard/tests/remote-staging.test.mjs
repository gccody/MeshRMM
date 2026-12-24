// The site's private storage for received files and recordings.
import assert from "node:assert/strict";
import test from "node:test";
import { STAGE_KEPT_MS, createStage, sweepStages } from "../features/remote/staging.ts";

function folder() {
  const items = new Map();
  return {
    kind: "directory",
    items,
    async getDirectoryHandle(name, { create = false } = {}) {
      if (!items.has(name)) {
        if (!create) throw new DOMException("absent", "NotFoundError");
        items.set(name, folder());
      }
      return items.get(name);
    },
    put(name, lastModified) {
      items.set(name, { kind: "file", getFile: async () => ({ lastModified }) });
    },
    async removeEntry(name) {
      items.delete(name);
    },
    async *entries() {
      yield* items.entries();
    },
    async *values() {
      yield* items.values();
    },
  };
}

// A browser whose pages may write files to the site's storage.
function browser() {
  const root = folder();
  const held = new Set();
  class FileSystemFileHandle {
    createWritable() {}
  }
  globalThis.FileSystemFileHandle = FileSystemFileHandle;
  Object.defineProperty(globalThis, "navigator", {
    configurable: true,
    value: {
      storage: { getDirectory: async () => root },
      locks: {
        async request(name, whileHeld) {
          held.add(name);
          await whileHeld();
          held.delete(name);
        },
        query: async () => ({ held: [...held].map((name) => ({ name })) }),
      },
    },
  });
  return { root, held, stages: () => [...(root.items.get("meshrmm-staged")?.items.keys() ?? [])] };
}

test("sweeping removes what a closed page left, once its download has read it", async () => {
  const { root, stages } = browser();
  const now = Date.now();
  // Nothing was ever received here: looking makes no folder.
  await sweepStages(now);
  assert.equal(root.items.size, 0);

  const staged = await root.getDirectoryHandle("meshrmm-staged", { create: true });
  const hourAgo = now - 60 * 60_000;
  const left = `${hourAgo}-left`;
  const finishing = `${hourAgo}-finishing`;
  (await staged.getDirectoryHandle(left, { create: true })).put("1", hourAgo + 1000);
  // A long transfer that ended a moment ago: its download may still read it.
  (await staged.getDirectoryHandle(finishing, { create: true })).put("1", now - 1000);
  await sweepStages(now);
  assert.deepEqual(stages(), [finishing]);
  await sweepStages(now + STAGE_KEPT_MS);
  assert.deepEqual(stages(), []);
});

test("a stage a page is using is never swept, however old, and is gone once removed", async () => {
  const { held, stages } = browser();
  const stage = await createStage();
  assert.equal(stages().length, 1);
  await sweepStages(Date.now() + 24 * 60 * 60_000);
  assert.equal(stages().length, 1);
  await stage.remove();
  assert.deepEqual(stages(), []);
  await new Promise((resolve) => setTimeout(resolve));
  assert.equal(held.size, 0);
});

test("without storage files can be written to there is no stage", async () => {
  delete globalThis.FileSystemFileHandle;
  assert.equal(await createStage(), null);
  await sweepStages();
});
