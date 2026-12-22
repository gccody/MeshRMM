import assert from "node:assert/strict";
import test from "node:test";
import { ClockOffset, Latency, latencyLines, summarize } from "../features/remote/latency.ts";

// The device's clock is this far ahead of the viewer's.
const AHEAD_US = 5_000_000_000;

// An exchange that took `outUs` to the device and `backUs` from it, with
// the clocks `offset` apart: the reply, and when it arrived.
const exchange = (sentUs, outUs, backUs, offset = AHEAD_US) => [
  { probe_sent_us: sentUs, received_us: sentUs + outUs + offset, sent_us: sentUs + outUs + 50 + offset },
  sentUs + outUs + 50 + backUs,
];

const within = (clock, nowUs, offset, errorUs) => {
  const estimate = clock.estimate(nowUs);
  assert.ok(Math.abs(estimate.offsetUs - offset) <= estimate.errorUs, `${estimate.offsetUs} ± ${estimate.errorUs}`);
  assert.ok(estimate.errorUs <= errorUs, `± ${estimate.errorUs}`);
};

test("the quickest exchanges decide how far apart the clocks are", () => {
  const clock = new ClockOffset();
  assert.equal(clock.estimate(0), null);
  assert.equal(clock.observe(...exchange(1_000_000, 1_000, 1_000)), 2_000);
  assert.deepEqual(clock.estimate(1_002_050), { offsetUs: AHEAD_US, errorUs: 1_000 });
  // Replies queued behind video for 400 ms say nothing against it.
  for (let second = 2; second < 12; second += 1) {
    clock.observe(...exchange(second * 1_000_000, 1_000, 400_000));
    within(clock, second * 1_000_000 + 401_050, AHEAD_US, 4_000);
  }
  // 100 ppm for ten minutes moves the clocks 60 ms apart.
  const drifting = new ClockOffset();
  for (let second = 1; second <= 600; second += 1) {
    const offset = AHEAD_US + second * 100;
    drifting.observe(...exchange(second * 1_000_000, 700, 900, offset));
    within(drifting, second * 1_000_000 + 1_650, offset, 1_000);
  }
  // A clock that jumped starts it over.
  drifting.observe(...exchange(601_000_000, 700, 900, -AHEAD_US));
  within(drifting, 601_001_650, -AHEAD_US, 800);
});

test("impossible clock replies are ignored", () => {
  const clock = new ClockOffset();
  assert.equal(clock.observe({ probe_sent_us: 100, received_us: 5, sent_us: 5 }, 50), null);
  assert.equal(clock.observe({ probe_sent_us: 100, received_us: 50, sent_us: 40 }, 200), null);
  assert.equal(clock.estimate(200), null);
});

test("a stage shows its median and 95th percentile", () => {
  assert.equal(summarize([]), null);
  assert.deepEqual(summarize(Array.from({ length: 100 }, (_, index) => (100 - index) * 1_000)), { typicalMs: 50, highMs: 95 });
  assert.deepEqual(summarize([1_500]), { typicalMs: 1.5, highMs: 1.5 });
});

test("each stage and the total are measured across the two clocks", () => {
  const latency = new Latency();
  // 12 ms to encode, 1 to queue, 20 to arrive, 5 to decode, 2 to draw.
  const draw = (atUs) => latency.frameDrawn({
    frame: { captureUs: atUs + AHEAD_US, encodedUs: atUs + 12_000 + AHEAD_US, sentUs: atUs + 13_000 + AHEAD_US },
    receivedUs: atUs + 33_000,
    decodedUs: atUs + 38_000,
    drawnUs: atUs + 40_000,
  });
  // Before the clocks are compared, only what one clock measures.
  draw(1_000_000);
  assert.equal(latencyLines(latency.report(1_040_000))[1], "  Device: capture and encode 12.0 / 12.0, send queue 1.0 / 1.0");
  assert.equal(latencyLines(latency.report(1_040_000))[2], "  Network: one way -- (estimated), round trip --");
  assert.equal(latencyLines(latency.report(1_040_000))[4], "  Capture to drawn: -- (waiting to compare the clocks)");

  latency.clockReply(...exchange(1_900_000, 500, 500));
  for (let index = 0; index < 60; index += 1) draw(2_000_000 + index * 16_667);
  assert.deepEqual(latencyLines(latency.report(1_901_050)).slice(0, 5), [
    "Latency in ms, typical / 95th percentile:",
    "  Device: capture and encode 12.0 / 12.0, send queue 1.0 / 1.0",
    "  Network: one way 20.0 / 20.0 (estimated), round trip 1.0 / 1.0",
    "  Browser: decode with its queue 5.0 / 5.0, draw 2.0 / 2.0",
    "  Capture to drawn: 40.0 / 40.0 (estimated, within 0.5)",
  ]);

  // Samples leave ten seconds after them.
  latency.frameDrawn({ frame: { captureUs: 0, encodedUs: 7_000, sentUs: 7_000 }, receivedUs: 60_000_000, decodedUs: 60_000_000, drawnUs: 60_000_000 });
  assert.deepEqual(latency.report(60_000_000).encode, { typicalMs: 7, highMs: 7 });
});
