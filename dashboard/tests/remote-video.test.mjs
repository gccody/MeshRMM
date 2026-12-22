import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  DEFAULT_ASSEMBLER_CONFIG,
  FrameAssembler,
  KEYFRAME_MIN_INTERVAL_US,
  KEYFRAME_RETRY_AFTER_US,
  KeyframeRequests,
  VideoPacketError,
  VideoReceiver,
  annexBUnits,
  parseVideoPacket,
} from "../features/remote/video.ts";
import { h264Codec } from "../features/remote/codec.ts";

// The packet the Rust protocol crate checks too
// (agent/protocol/tests/web_viewer.rs).
const FIXTURE = JSON.parse(readFileSync(new URL("../../agent/protocol/tests/fixtures/web-viewer-video-packet.json", import.meta.url), "utf8"));
const fromHex = (text) => Uint8Array.from(Buffer.from(text, "hex"));

const STALE_AFTER_US = DEFAULT_ASSEMBLER_CONFIG.staleAfterUs;
const REORDER_WAIT_US = DEFAULT_ASSEMBLER_CONFIG.reorderWaitUs;
const bytes = (text) => new TextEncoder().encode(text);

// A frame of stream 7, a keyframe when it is frame 1, as in the Rust tests.
function frame(id, data, overrides = {}) {
  return { streamId: 7, frameId: id, captureUs: 100, encodedUs: 110, sentUs: 120, keyframe: id === 1, data: typeof data === "string" ? bytes(data) : data, ...overrides };
}

function fragments(source, size = 3) {
  const count = Math.ceil(source.data.length / size);
  return Array.from({ length: count }, (_, index) => ({
    streamId: source.streamId,
    frameId: source.frameId,
    captureUs: source.captureUs,
    encodedUs: source.encodedUs,
    sentUs: source.sentUs,
    keyframe: source.keyframe,
    index,
    count,
    payload: source.data.subarray(index * size, (index + 1) * size),
  }));
}

const pushAll = (assembler, packets, nowUs) => packets.flatMap((packet) => assembler.push(packet, nowUs));
const ids = (frames) => frames.map((released) => released.frameId);

test("the browser parses a video packet as the Agent writes it", () => {
  const packet = parseVideoPacket(fromHex(FIXTURE.bytes));
  const expected = FIXTURE.packet;
  assert.equal(packet.streamId, expected.stream_id);
  assert.equal(packet.frameId, expected.frame_id);
  assert.equal(packet.captureUs, expected.capture_timestamp_us);
  assert.equal(packet.encodedUs, expected.encode_complete_timestamp_us);
  assert.equal(packet.sentUs, expected.send_timestamp_us);
  assert.equal(packet.keyframe, expected.keyframe);
  assert.equal(packet.index, expected.packet_index);
  assert.equal(packet.count, expected.packet_count);
  assert.deepEqual(packet.payload, fromHex(expected.payload));
});

test("malformed video packets are refused", () => {
  const good = fromHex(FIXTURE.bytes);
  const broken = (change) => {
    const copy = good.slice();
    change(copy);
    return copy;
  };
  for (const packet of [
    new Uint8Array(0),
    good.subarray(0, 55),
    broken((copy) => { copy[0] = 0; }),
    broken((copy) => { copy[4] = 2; }),
    broken((copy) => { copy[7] = 57; }),
    broken((copy) => { copy[49] = 3; }), // index 3 of 3
    good.subarray(0, good.length - 1),
    broken((copy) => { copy[16] = 0x01; }), // a frame ID past 2^53
  ]) {
    assert.throws(() => parseVideoPacket(packet), VideoPacketError);
  }
});

test("fragments are put back together in whatever order they arrive", () => {
  const source = frame(1, "abcdefghij");
  const packets = fragments(source);
  const assembler = new FrameAssembler();
  for (const [index, nowUs] of [[2, 1], [0, 2], [3, 3]]) assert.deepEqual(assembler.push(packets[index], nowUs), []);
  assert.deepEqual(assembler.push(packets[1], 4), [source]);
});

test("a retransmitted fragment completes its frame and frames go in order", () => {
  const assembler = new FrameAssembler();
  const keyframe = frame(1, "key");
  const [second, third] = [frame(2, "abcdef"), frame(3, "ghijkl")];
  const [secondPackets, thirdPackets] = [fragments(second), fragments(third)];
  assert.deepEqual(pushAll(assembler, fragments(keyframe), 1_000), [keyframe]);
  // Frame 2's first fragment is lost; frame 3 completes.
  assert.deepEqual(pushAll(assembler, secondPackets.slice(1), 2_000), []);
  assert.deepEqual(pushAll(assembler, thirdPackets, 18_000), []);
  assert.equal(assembler.deadlineUs(), 2_000 + STALE_AFTER_US);
  // Its retransmission a round trip later releases both, in order.
  assert.deepEqual(assembler.push(secondPackets[0], 80_000), [second, third]);
  assert.equal(assembler.deadlineUs(), null);
  assert.equal(assembler.stats.incompleteDropped, 0);
  assert.equal(assembler.stats.stalePackets, 0);
  assert.equal(assembler.stats.completed, 3);
});

test("with nothing lost, each frame goes with its last fragment", () => {
  const assembler = new FrameAssembler();
  const frames = [1, 2, 3, 4].map((id) => frame(id, "abcdefgh"));
  const packets = frames.map((source) => fragments(source));
  let nowUs = 1_000;
  assert.deepEqual(assembler.push(packets[0][0], nowUs), []);
  frames.forEach((source, index) => {
    assert.deepEqual(assembler.push(packets[index][1], nowUs), []);
    // The next frame starts before this one's last fragment.
    if (packets[index + 1]) assert.deepEqual(assembler.push(packets[index + 1][0], nowUs), []);
    nowUs += 100;
    assert.deepEqual(assembler.push(packets[index][2], nowUs), [source], `frame ${index + 1}`);
  });
  assert.equal(assembler.deadlineUs(), null);
  assert.equal(assembler.stats.incompleteDropped, 0);
});

test("a fragment that never comes releases the frames after it once they waited", () => {
  const assembler = new FrameAssembler({ ...DEFAULT_ASSEMBLER_CONFIG, reorderWaitUs: 100_000 });
  const lost = fragments(frame(2, "abcdef"));
  const third = frame(3, "ghi");
  pushAll(assembler, fragments(frame(1, "key")), 1_000);
  assert.deepEqual(pushAll(assembler, lost.slice(1), 2_000), []);
  assert.deepEqual(pushAll(assembler, fragments(third), 18_000), []);
  assert.deepEqual(pushAll(assembler, fragments(frame(4, "jkl")), 34_000), []);
  // The wait starts when the first newer frame completed.
  const deadlineUs = 18_000 + 100_000;
  assert.equal(assembler.deadlineUs(), deadlineUs);
  assert.deepEqual(assembler.expire(deadlineUs - 1), []);
  assert.deepEqual(ids(assembler.expire(deadlineUs)), [3, 4]);
  assert.equal(assembler.stats.incompleteDropped, 1);
  // The missing fragment, when it comes, is late, as is one of a frame
  // already released.
  assert.deepEqual(assembler.push(lost[0], deadlineUs + 1), []);
  assert.deepEqual(assembler.push(fragments(third)[0], deadlineUs + 2), []);
  assert.equal(assembler.stats.stalePackets, 2);
  assert.equal(assembler.stats.incompleteDropped, 1);
});

test("a frame of which nothing came is given up too", () => {
  const assembler = new FrameAssembler();
  pushAll(assembler, fragments(frame(1, "key")), 1_000);
  assert.deepEqual(pushAll(assembler, fragments(frame(3, "abc")), 34_000), []);
  assert.deepEqual(ids(pushAll(assembler, fragments(frame(4, "def")), 34_000 + REORDER_WAIT_US)), [3, 4]);
  assert.deepEqual(assembler.push(fragments(frame(2, "ghi"))[0], 400_000), []);
  assert.equal(assembler.stats.stalePackets, 1);
});

test("a complete keyframe goes at once and supersedes older frames", () => {
  const assembler = new FrameAssembler();
  pushAll(assembler, fragments(frame(1, "key")), 1_000);
  const incomplete = fragments(frame(2, "abcdef"));
  assembler.push(incomplete[0], 2_000);
  const keyframe = frame(3, "key", { keyframe: true });
  assert.deepEqual(pushAll(assembler, fragments(keyframe), 18_000), [keyframe]);
  assert.equal(assembler.stats.incompleteDropped, 0);
  assert.equal(assembler.deadlineUs(), null);
  assert.deepEqual(assembler.push(incomplete[1], 19_000), []);
  assert.equal(assembler.stats.stalePackets, 1);
});

test("frames after an incomplete keyframe wait for it while its fragments come", () => {
  const keyframe = frame(1, "keyframe");
  const keyframePackets = fragments(keyframe, 4);
  const [second, third] = [frame(2, "delta"), frame(3, "delta")];
  const assembler = new FrameAssembler();
  assert.deepEqual(assembler.push(keyframePackets[0], 1_000), []);
  assert.deepEqual(pushAll(assembler, fragments(second), 2_000), []);
  assert.deepEqual(pushAll(assembler, fragments(third), 3_000), []);
  assert.equal(assembler.deadlineUs(), 1_000 + STALE_AFTER_US);
  assert.deepEqual(assembler.expire(1_000 + STALE_AFTER_US - 1), []);
  assert.deepEqual(assembler.push(keyframePackets[1], 1_000 + STALE_AFTER_US - 1), [keyframe, second, third]);
});

test("a keyframe paced out slowly is kept while its fragments keep coming", () => {
  const keyframe = frame(1, new Uint8Array(100).fill(7));
  const packets = fragments(keyframe, 10);
  const assembler = new FrameAssembler();
  packets.slice(0, -1).forEach((packet, index) => {
    const nowUs = 1_000_000 + index * 100_000;
    assert.deepEqual(assembler.push(packet, nowUs), []);
    assert.deepEqual(assembler.expire(nowUs + 99_000), []);
  });
  assert.deepEqual(assembler.push(packets.at(-1), 1_900_000), [keyframe]);
  // One whose fragments stop expires after the stale time.
  const stalled = fragments(frame(2, new Uint8Array(100).fill(7)), 10);
  assembler.push(stalled[0], 2_000_000);
  assembler.push(stalled[1], 2_100_000);
  assembler.expire(2_100_000 + STALE_AFTER_US - 1);
  assert.equal(assembler.stats.incompleteDropped, 0);
  assembler.expire(2_100_000 + STALE_AFTER_US);
  assert.equal(assembler.stats.incompleteDropped, 1);
});

test("duplicate fragments are ignored", () => {
  const packets = fragments(frame(1, "abcdef"));
  const assembler = new FrameAssembler();
  assembler.push(packets[0], 1);
  assembler.push(packets[0], 2);
  assert.equal(assembler.stats.duplicatePackets, 1);
  pushAll(assembler, packets.slice(1), 3);
  const waiting = fragments(frame(3, "abc"));
  pushAll(assembler, waiting, 4);
  assembler.push(waiting[0], 5);
  assert.equal(assembler.stats.duplicatePackets, 2);
});

test("a new stream starts afresh and the old one's packets are late", () => {
  const assembler = new FrameAssembler();
  pushAll(assembler, fragments(frame(1, "key")), 1_000);
  const old = fragments(frame(5, "abcdef"));
  assembler.push(old[0], 2_000);
  const keyframe = frame(1, "new", { streamId: 8 });
  assert.deepEqual(pushAll(assembler, fragments(keyframe), 3_000), [keyframe]);
  assert.equal(assembler.deadlineUs(), null);
  assert.deepEqual(assembler.push(old[1], 4_000), []);
  assert.equal(assembler.stats.stalePackets, 1);
  assert.equal(assembler.stats.incompleteDropped, 0);
});

test("garbage never makes the assembler hold more than its limits", () => {
  const config = { ...DEFAULT_ASSEMBLER_CONFIG, maxFrameBytes: 1_000, maxPackets: 64, maxHeldFrames: 4, maxHeldBytes: 2_500 };
  const assembler = new FrameAssembler(config);
  let seed = 0x12345678;
  const next = (bound) => {
    seed ^= seed << 13;
    seed ^= seed >>> 17;
    seed ^= seed << 5;
    return (seed >>> 0) % bound;
  };
  let released = 0;
  for (let step = 0; step < 50_000; step += 1) {
    const count = 1 + next(80);
    released += assembler.push({
      streamId: 1 + next(3),
      frameId: next(64),
      captureUs: next(2),
      encodedUs: 0,
      sentUs: 0,
      keyframe: next(8) === 0,
      index: next(count + 1),
      count,
      payload: new Uint8Array(next(1_200)),
    }, step * 1_000).length;
    const held = assembler.deadlineUs();
    assert.ok(held === null || Number.isFinite(held));
  }
  assert.ok(released > 0);
});

test("after a lost frame, deltas wait for a keyframe, which is asked for", () => {
  const receiver = new VideoReceiver();
  const take = (source, nowUs) => fragments(source).reduce((received, packet) => {
    const next = receiver.receive(packet, nowUs);
    return { frames: [...received.frames, ...next.frames], requestKeyframe: received.requestKeyframe || next.requestKeyframe };
  }, { frames: [], requestKeyframe: false });

  // A stream starts with its keyframe: a delta before it waits for the
  // frames before it, then can't be decoded, so a keyframe is asked for.
  let received = take(frame(2, "delta"), 1_000);
  assert.deepEqual(received, { frames: [], requestKeyframe: false });
  assert.deepEqual(receiver.poll(1_000 + REORDER_WAIT_US), { frames: [], requestKeyframe: true });
  received = take(frame(3, "key", { keyframe: true }), 300_000);
  assert.deepEqual(ids(received.frames), [3]);
  assert.deepEqual(ids(take(frame(4, "abc"), 310_000).frames), [4]);
  // Frame 5 never comes: frame 6 waits, goes after the wait past a gap, and
  // deltas are dropped until a keyframe.
  assert.deepEqual(take(frame(6, "abc"), 320_000).frames, []);
  assert.deepEqual(receiver.poll(320_000 + REORDER_WAIT_US), { frames: [], requestKeyframe: true });
  assert.deepEqual(take(frame(7, "abc"), 600_000), { frames: [], requestKeyframe: true });
  assert.deepEqual(ids(take(frame(8, "key", { keyframe: true }), 610_000).frames), [8]);
  assert.deepEqual(ids(take(frame(9, "abc"), 620_000).frames), [9]);
  // The decoder can ask for one too.
  receiver.markLoss();
  assert.equal(take(frame(10, "abc"), 330_000).requestKeyframe, true);
});

test("keyframe requests are paced and retried until one arrives", () => {
  const requests = new KeyframeRequests();
  assert.equal(requests.request(7, 0), true);
  // Asked again too soon, or not yet answered: wait.
  assert.equal(requests.request(7, 1_000), false);
  assert.equal(requests.poll(KEYFRAME_MIN_INTERVAL_US), null);
  assert.equal(requests.poll(KEYFRAME_RETRY_AFTER_US), 7);
  assert.equal(requests.poll(KEYFRAME_RETRY_AFTER_US + 1), null);
  requests.keyframeArrived(7);
  assert.equal(requests.poll(10 * KEYFRAME_RETRY_AFTER_US), null);
  // After an answer the next loss may ask once the short interval passed.
  assert.equal(requests.request(7, KEYFRAME_RETRY_AFTER_US + KEYFRAME_MIN_INTERVAL_US - 1), false);
  assert.equal(requests.poll(KEYFRAME_RETRY_AFTER_US + KEYFRAME_MIN_INTERVAL_US), 7);
  // A new stream asks at once.
  assert.equal(requests.request(8, KEYFRAME_RETRY_AFTER_US + KEYFRAME_MIN_INTERVAL_US + 1), true);
  requests.reset();
  assert.equal(requests.poll(100 * KEYFRAME_RETRY_AFTER_US), null);
});

test("an H.264 keyframe names its codec for the decoder", () => {
  const keyframe = fromHex("00000001674d4028abcdef0000000168ee3c8000000165888040");
  assert.deepEqual(annexBUnits(keyframe).map((unit) => unit[0] & 0x1f), [7, 8, 5]);
  assert.equal(h264Codec(keyframe), "avc1.4d4028");
  // High profile, behind three-byte start codes.
  assert.equal(h264Codec(fromHex("00000167640028abcd00000165")), "avc1.640028");
  assert.equal(h264Codec(fromHex("0000016742c01f0000016588")), "avc1.42c01f");
  assert.equal(h264Codec(fromHex("000000016588")), null);
});
