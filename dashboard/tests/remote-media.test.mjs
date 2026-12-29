import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { crc32 } from "node:zlib";
import { OPUS_RATE, OpusTimeline, Playout, parseOpus, parsePcm } from "../features/remote/audio.ts";
import { H265_SPS, codecString, hevcProfile, parameterSet, profileLabel, sameProfile, supportsChroma } from "../features/remote/codec.ts";
import { codecPrivate, matroskaCluster, matroskaHeader } from "../features/remote/matroska.ts";
import { Recorder, lossText, recordingName, safeName } from "../features/remote/recording.ts";
import { VideoPresenter } from "../features/remote/presenter.ts";
import { annexBUnits } from "../features/remote/video.ts";
import { Crc32, zipBlob } from "../features/remote/zip.ts";

// One-frame 64×48 videos the native viewer's tests use too.
const fixture = (name) => new Uint8Array(readFileSync(new URL(`../../remote/tests/fixtures/${name}`, import.meta.url)));
const FIXTURES = [
  ["yuv420p.h264", "H264", "Nv12", "avc1.64000a"],
  ["yuv444p.h264", "H264", "Ayuv", "avc1.f4000a"],
  ["yuv420p-software.h264", "H264", "Nv12", "avc1.4d4014"],
  ["yuv420p.hevc", "H265", "Nv12", "hev1.1.6.L30.90"],
  ["yuv444p.hevc", "H265", "Ayuv", "hev1.4.10.L30.9E.8"],
];

const includes = (haystack, needle) => Buffer.from(haystack).includes(Buffer.from(needle));

test("WebCodecs codec strings come from the stream's parameter sets", () => {
  for (const [name, codec, , expected] of FIXTURES) assert.equal(codecString(codec, fixture(name)), expected, name);
  // No parameter sets, no codec.
  assert.equal(codecString("H264", new Uint8Array([0, 0, 0, 1, 0x65, 0x88])), null);
  assert.equal(codecString("H265", new Uint8Array([0, 0, 0, 1, 0x26, 0x01, 0xaf])), null);

  const main = hevcProfile(parameterSet("H265", fixture("yuv420p.hevc"), H265_SPS));
  assert.deepEqual({ profile: main.profile, tier: main.tier, level: main.level, compatibility: main.compatibility >>> 0 }, { profile: 1, tier: 0, level: 30, compatibility: 0x60000000 });
  const range = hevcProfile(parameterSet("H265", fixture("yuv444p.hevc"), H265_SPS));
  assert.equal(range.profile, 4);
});

test("profiles are named and compared as the technician sees them", () => {
  assert.equal(profileLabel({ codec: "H265", chroma: "Yuv444" }), "H.265 4:4:4");
  assert.equal(profileLabel({ codec: "H264", chroma: "Yuv420" }), "H.264 4:2:0");
  assert.equal(sameProfile({ codec: "H264", chroma: "Yuv420" }, { codec: "H264", chroma: "Yuv420" }), true);
  assert.equal(sameProfile({ codec: "H264", chroma: "Yuv420" }, { codec: "H265", chroma: "Yuv420" }), false);
  const profiles = [{ codec: "H264", chroma: "Yuv420" }, { codec: "H265", chroma: "Yuv444" }];
  assert.equal(supportsChroma(profiles, "Yuv444"), true);
  assert.equal(supportsChroma(profiles.slice(0, 1), "Yuv444"), false);
});

test("recordings are Matroska files of length-prefixed NAL units", () => {
  for (const [name, codec, pixelFormat] of FIXTURES) {
    const data = fixture(name);
    const format = { width: 64, height: 48, source_width: 64, source_height: 48, frames_per_second: 30, codec, pixel_format: pixelFormat, bitrate_bits_per_second: 1_000_000 };
    const header = matroskaHeader(format, data);
    assert.deepEqual([...header.subarray(0, 4)], [0x1a, 0x45, 0xdf, 0xa3], name);
    assert.ok(includes(header, "matroska"), name);
    assert.ok(includes(header, codec === "H264" ? "V_MPEG4/ISO/AVC" : "V_MPEGH/ISO/HEVC"), name);
    const config = codecPrivate(codec, data);
    // avcC and hvcC both start with version 1 and the stream's profile.
    assert.equal(config[0], 1, name);
    assert.ok(includes(header, config), name);

    const cluster = matroskaCluster(data, true, 771);
    assert.deepEqual([...cluster.subarray(0, 4)], [0x1f, 0x43, 0xb6, 0x75], name);
    // The cluster's timestamp, 771 ms.
    assert.ok(includes(cluster, [0xe7, 0x82, 0x03, 0x03]), name);
    // Each NAL unit, after its length.
    for (const unit of annexBUnits(data)) {
      const length = [unit.length >>> 24, (unit.length >>> 16) & 0xff, (unit.length >>> 8) & 0xff, unit.length & 0xff];
      assert.ok(includes(cluster, [...length, ...unit]), name);
    }
  }
  // A keyframe without parameter sets can't start a recording.
  assert.throws(() => codecPrivate("H264", new Uint8Array([0, 0, 0, 1, 0x65, 0x88])));
  assert.throws(() => codecPrivate("H265", new Uint8Array(10)));
});

test("recordings are named for the device and the time", () => {
  assert.equal(recordingName("Front desk: PC/1", new Date(2026, 0, 2, 3, 4, 5)), "MeshRMM Front desk PC 1 2026-01-02 03.04.05");
  assert.equal(safeName("  ..  "), "device");
  assert.equal(safeName("trailing dot."), "trailing dot");
  assert.equal(lossText({ gaps: 0, frames: 0, ms: 0 }), "");
  assert.equal(lossText({ gaps: 2, frames: 30, ms: 1000 }), "Writing fell behind 2 times, so about 1.0 seconds of video (30 frames) are missing from the recording. ");
});

// The archive's items, read back as an unzip tool reads them: from the end
// of central directory, through ZIP64's when the counts overflow.
async function readZip(blob) {
  const data = new Uint8Array(await blob.arrayBuffer());
  const view = new DataView(data.buffer);
  let end = data.length - 22;
  while (view.getUint32(end, true) !== 0x06054b50) end -= 1;
  let count = view.getUint16(end + 10, true);
  let offset = view.getUint32(end + 16, true);
  if (count === 0xffff || offset === 0xffffffff) {
    const locator = end - 20;
    assert.equal(view.getUint32(locator, true), 0x07064b50);
    const zip64 = Number(view.getBigUint64(locator + 8, true));
    assert.equal(view.getUint32(zip64, true), 0x06064b50);
    count = Number(view.getBigUint64(zip64 + 32, true));
    offset = Number(view.getBigUint64(zip64 + 48, true));
  }
  const items = [];
  for (let index = 0; index < count; index += 1) {
    assert.equal(view.getUint32(offset, true), 0x02014b50);
    const nameLength = view.getUint16(offset + 28, true);
    const local = view.getUint32(offset + 42, true);
    const size = view.getUint32(offset + 24, true);
    assert.equal(view.getUint32(local, true), 0x04034b50);
    const start = local + 30 + view.getUint16(local + 26, true) + view.getUint16(local + 28, true);
    items.push({
      name: new TextDecoder().decode(data.subarray(offset + 46, offset + 46 + nameLength)),
      flags: view.getUint16(offset + 8, true),
      crc: view.getUint32(offset + 16, true),
      external: view.getUint32(offset + 38, true),
      data: data.subarray(start, start + size),
    });
    offset += 46 + nameLength + view.getUint16(offset + 30, true) + view.getUint16(offset + 32, true);
  }
  return items;
}

const zipItem = (path, text) => {
  if (text === null) return { path, data: null, crc: 0 };
  const data = new TextEncoder().encode(text);
  const crc = new Crc32();
  crc.update(data.subarray(0, 3));
  crc.update(data.subarray(3));
  return { path, data: new Blob([data]), crc: crc.value };
};

test("received files download as a stored ZIP with UTF-8 names", async () => {
  const hashed = zipItem("x", "hello world");
  assert.equal(hashed.crc, crc32("hello world"));
  const items = await readZip(zipBlob([zipItem("Reports", null), zipItem("Reports/q1.txt", "first quarter"), zipItem("Résumé.txt", "ok")]));
  assert.deepEqual(items.map((item) => item.name), ["Reports/", "Reports/q1.txt", "Résumé.txt"]);
  assert.ok(items.every((item) => item.flags & 0x0800), "names are UTF-8");
  assert.equal(items[0].external & 0x10, 0x10, "a folder is a directory");
  assert.equal(new TextDecoder().decode(items[1].data), "first quarter");
  assert.equal(items[1].crc, crc32("first quarter"));

  // More items than a ZIP's own count holds.
  const many = await readZip(zipBlob(Array.from({ length: 0x10001 }, (_, index) => zipItem(`f${index}`, index === 0x10000 ? "last" : ""))));
  assert.equal(many.length, 0x10001);
  assert.equal(new TextDecoder().decode(many.at(-1).data), "last");
});

// Counts where `needle` starts in `haystack`.
function occurrences(haystack, needle) {
  let count = 0;
  for (let at = Buffer.from(haystack).indexOf(Buffer.from(needle)); at >= 0; at = Buffer.from(haystack).indexOf(Buffer.from(needle), at + 1)) count += 1;
  return count;
}

test("a recording keeps every frame it queued, a part for each stream, and downloads when stopped", async (context) => {
  // The page's download link, as far as a download uses one.
  const downloads = [];
  const blobs = new Map();
  globalThis.document = {
    createElement: () => ({ click() { downloads.push({ name: this.download, blob: blobs.get(this.href) }); }, remove() {} }),
    body: { append() {} },
  };
  context.after(() => { delete globalThis.document; });
  context.mock.method(URL, "createObjectURL", (blob) => { const url = `blob:${blobs.size}`; blobs.set(url, blob); return url; });
  context.mock.method(URL, "revokeObjectURL", () => {});
  context.mock.timers.enable({ apis: ["setTimeout"] });

  const keyframes = [];
  const recorder = new Recorder({ requestKeyframe: (streamId) => keyframes.push(streamId), onChange: () => {}, now: () => 50_000 });
  await recorder.start("Front desk");
  assert.equal(await new Recorder({ requestKeyframe() {}, onChange() {} }).stop(), null);
  assert.equal(recorder.active, true);
  const format = (codec) => ({ width: 64, height: 48, source_width: 64, source_height: 48, frames_per_second: 30, codec, pixel_format: "Nv12", bitrate_bits_per_second: 1_000_000 });
  const h264 = fixture("yuv420p-software.h264");
  const hevc = fixture("yuv420p.hevc");
  // A frame before the stream's first keyframe can't start a part.
  recorder.frame({ streamId: 1, frameId: 1, captureUs: 0, keyframe: false, data: h264 }, format("H264"), 1);
  for (let index = 0; index < 30; index += 1) recorder.frame({ streamId: 1, frameId: index + 2, captureUs: index * 33_333, keyframe: true, data: h264 }, format("H264"), 1);
  // The display changed: a new stream, in a part of its own.
  for (let index = 0; index < 5; index += 1) recorder.frame({ streamId: 2, frameId: index + 1, captureUs: 9_000_000 + index * 33_333, keyframe: true, data: hevc }, format("H265"), 1);
  const notice = await recorder.stop();
  assert.equal(recorder.active, false);
  assert.deepEqual(keyframes, []);
  assert.equal(downloads.length, 1);
  assert.match(downloads[0].name, /^MeshRMM Front desk \d{4}-\d\d-\d\d \d\d\.\d\d\.\d\d\.zip$/u);
  assert.deepEqual(notice, { text: `Recording downloaded as “${downloads[0].name}”.`, problem: false });
  const parts = await readZip(downloads[0].blob);
  assert.deepEqual(parts.map((part) => part.name.replace(/^.* part /u, "part ")), ["part 1.mkv", "part 2.mkv"]);
  assert.equal(occurrences(parts[0].data, [0x1f, 0x43, 0xb6, 0x75]), 30, "every queued frame of the first stream");
  assert.equal(occurrences(parts[1].data, [0x1f, 0x43, 0xb6, 0x75]), 5);
  assert.ok(includes(parts[1].data, "V_MPEGH/ISO/HEVC"));

  // Nothing recorded, nothing downloaded.
  await recorder.start("Front desk");
  assert.deepEqual(await recorder.stop(), { text: "Recording stopped before any video was received; no file saved.", problem: true });
  assert.equal(downloads.length, 1);
});

// Each cluster's time in a Matroska part, in milliseconds from its start.
function clusterTimes(data) {
  const bytes = Buffer.from(data);
  const cluster = Buffer.from([0x1f, 0x43, 0xb6, 0x75]);
  const times = [];
  for (let at = bytes.indexOf(cluster); at >= 0; at = bytes.indexOf(cluster, at + 1)) {
    // Past the ID and the cluster's size, its timestamp comes first.
    let inner = at + 4;
    inner += Math.clz32(bytes[inner]) - 23;
    assert.equal(bytes[inner], 0xe7);
    const length = bytes[inner + 1] & 0x7f;
    times.push(bytes.subarray(inner + 2, inner + 2 + length).reduce((value, byte) => value * 256 + byte, 0));
  }
  return times;
}

test("a reconnection's stream gets a part of its own, timed from its own start, whatever its ID", async (context) => {
  const downloads = [];
  const blobs = new Map();
  globalThis.document = {
    createElement: () => ({ click() { downloads.push({ name: this.download, blob: blobs.get(this.href) }); }, remove() {} }),
    body: { append() {} },
  };
  context.after(() => { delete globalThis.document; });
  context.mock.method(URL, "createObjectURL", (blob) => { const url = `blob:${blobs.size}`; blobs.set(url, blob); return url; });
  context.mock.method(URL, "revokeObjectURL", () => {});
  context.mock.timers.enable({ apis: ["setTimeout"] });

  const recorder = new Recorder({ requestKeyframe() {}, onChange() {}, now: () => 50_000 });
  await recorder.start("Front desk");
  const format = { width: 64, height: 48, source_width: 64, source_height: 48, frames_per_second: 30, codec: "H264", pixel_format: "Nv12", bitrate_bits_per_second: 1_000_000 };
  const h264 = fixture("yuv420p-software.h264");
  // Before the device restarted and after: the same stream ID on the new
  // connection, and a capture clock that started over.
  for (const [connection, startUs] of [[1, 3_600_000_000], [2, 123_000_000]]) {
    for (let index = 0; index < 3; index += 1) {
      recorder.frame({ streamId: 2, frameId: index + 1, captureUs: startUs + index * 33_333, keyframe: index === 0, data: h264 }, format, connection);
    }
  }
  await recorder.stop();
  assert.equal(downloads.length, 1);
  assert.match(downloads[0].name, /\.zip$/u);
  const parts = await readZip(downloads[0].blob);
  assert.deepEqual(parts.map((part) => part.name.replace(/^.* part /u, "part ")), ["part 1.mkv", "part 2.mkv"]);
  assert.deepEqual(parts.map((part) => clusterTimes(part.data)), [[0, 33, 66], [0, 33, 66]]);
});

const pcm = (rate, channels, samples) => {
  const bytes = new Uint8Array(6 + samples.length * 2);
  const view = new DataView(bytes.buffer);
  view.setUint32(0, rate, true);
  view.setUint16(4, channels, true);
  samples.forEach((sample, index) => view.setInt16(6 + index * 2, sample, true));
  return bytes;
};

test("audio packets are read as the Agent writes them", () => {
  const packet = parsePcm(pcm(48_000, 2, [16_384, -32_768, 0, 32_767]));
  assert.equal(packet.rate, 48_000);
  assert.equal(packet.frames, 2);
  assert.deepEqual([...packet.planes[0]], [0.5, 0]);
  assert.deepEqual([...packet.planes[1]], [-1, 32_767 / 32_768]);
  assert.equal(parsePcm(pcm(7_999, 1, [0])), null);
  assert.equal(parsePcm(pcm(48_000, 9, [0])), null);
  assert.equal(parsePcm(pcm(48_000, 2, [0])), null, "half a frame");
  assert.equal(parsePcm(new Uint8Array(16_001)), null);

  assert.deepEqual(parseOpus(new Uint8Array([0x34, 0x12, 0xfc])), { sequence: 0x1234, payload: new Uint8Array([0xfc]) });
  assert.equal(parseOpus(new Uint8Array([1, 2])), null);
  assert.equal(parseOpus(new Uint8Array(2 + 1276)), null);
  assert.equal(OPUS_RATE, 48_000);
});

test("Opus packets keep their time across losses, and a new stream starts over", () => {
  const timeline = new OpusTimeline();
  assert.deepEqual(timeline.next(65_534), { timestamp: 0, reset: true });
  assert.deepEqual(timeline.next(65_535), { timestamp: 20_000, reset: false });
  // Two lost across the wrap, covered.
  assert.deepEqual(timeline.next(2), { timestamp: 80_000, reset: false });
  // Older than one played.
  assert.equal(timeline.next(1), null);
  // The encoder restarted: its sequence jumped by six.
  assert.deepEqual(timeline.next(9), { timestamp: 120_000, reset: true });
  assert.deepEqual(timeline.next(10), { timestamp: 140_000, reset: false });
});

test("playback keeps a lead that grows after an underrun and comes down when unused", () => {
  const playout = new Playout();
  const frame = 0.02;
  assert.deepEqual(playout.schedule(1, frame), { at: 1.05, rate: 1 });
  // On time: right after the one before.
  assert.equal(playout.schedule(1.02, frame).at, 1.07);
  // Ran dry: starts again with 20 ms more lead.
  assert.equal(playout.schedule(1.2, frame).at, 1.2 + 0.07);
  assert.equal(playout.stats(1.2).underruns, 1);
  assert.equal(playout.stats(1.2).targetMs.toFixed(0), "70");
  // Far ahead of the lead: dropped.
  for (let index = 0; index < 10; index += 1) playout.schedule(1.2, frame);
  assert.ok(playout.stats(1.2).dropped > 0);
  // Two packets lost: the next follows the one before after their silence.
  const fresh = new Playout();
  fresh.schedule(5, frame);
  assert.equal(fresh.schedule(5.06, frame, 0.04).at.toFixed(3), "5.110");

  // A steady stream with lead to spare: after ten seconds the lead shrinks.
  const steady = new Playout();
  let now = 10;
  steady.schedule(now, frame);
  for (let index = 0; index < 600; index += 1) {
    now += frame;
    const played = steady.schedule(now, frame);
    assert.ok(played.rate >= 0.998 && played.rate <= 1.002, "speed changes stay inaudible");
  }
  assert.ok(steady.stats(now).targetMs < 50);
});

test("a busy decoder keeps reference frames but paints only timely pictures from the current stream", (t) => {
  let now = 0;
  t.mock.method(performance, "now", () => now);
  let output;
  const decoded = [];
  const drawn = [];
  const closed = [];
  const original = { VideoDecoder: globalThis.VideoDecoder, EncodedVideoChunk: globalThis.EncodedVideoChunk };
  t.after(() => {
    for (const [key, value] of Object.entries(original)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  });
  globalThis.VideoDecoder = class {
    constructor(callbacks) { output = callbacks.output; }
    configure() { this.state = "configured"; }
    decode(chunk) { decoded.push(chunk.timestamp); }
    reset() { this.state = "unconfigured"; }
    close() { this.state = "closed"; }
  };
  globalThis.EncodedVideoChunk = class {
    constructor({ timestamp }) { this.timestamp = timestamp; }
  };
  const presenter = new VideoPresenter({ onSize() {}, onDrawn() {} });
  presenter.attach({ getContext: () => ({ drawImage: (picture) => drawn.push(picture.timestamp) }) });
  const data = fixture("yuv420p.h264");
  const send = (captureUs, streamId = 1, keyframe = false) =>
    presenter.decode({ captureUs, streamId, keyframe, data }, { codec: "H264", pixel_format: "Nv12" });
  const paint = (timestamp, displayWidth = 64) =>
    output({ timestamp, displayWidth, displayHeight: 48, close() { closed.push(timestamp); } });

  send(1, 1, true);
  for (let index = 2; index <= 6; index++) send(index);
  now = 40;
  paint(1);
  paint(2); // late with a newer picture waiting
  paint(3, 96); // resizing always paints
  now += 50;
  paint(4, 96); // a sustained backlog must still paint
  paint(5, 96);
  paint(6, 96); // last picture
  send(7);
  send(8, 2, true);
  send(9, 2);
  now += 40;
  paint(7, 96); // old monitor
  paint(8, 96);
  presenter.close();
  paint(9, 96);
  assert.deepEqual(decoded, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
  assert.deepEqual(drawn, [1, 3, 4, 6, 8]);
  assert.deepEqual(closed, decoded);
  assert.equal(presenter.stats.skipped, 2);
});
