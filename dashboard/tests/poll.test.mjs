import assert from "node:assert/strict";
import test from "node:test";
import { pollEvery } from "../lib/poll.ts";

const settle = async () => {
  for (let turn = 0; turn < 5; turn += 1) await Promise.resolve();
};

test("polling goes on after a read that failed, and waits for a slow one", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const answers = [];
  const stop = pollEvery(1000, () => new Promise((resolve, reject) => answers.push({ resolve, reject })));
  assert.equal(answers.length, 0);
  t.mock.timers.tick(1000);
  assert.equal(answers.length, 1);
  // Still reading: another isn't started over it.
  t.mock.timers.tick(5000);
  assert.equal(answers.length, 1);
  answers[0].reject(new Error("offline"));
  await settle();
  t.mock.timers.tick(1000);
  assert.equal(answers.length, 2);
  answers[1].resolve();
  await settle();
  t.mock.timers.tick(1000);
  assert.equal(answers.length, 3);
  // Stopped during a read, it doesn't start again.
  stop();
  answers[2].resolve();
  await settle();
  t.mock.timers.tick(5000);
  assert.equal(answers.length, 3);
});
