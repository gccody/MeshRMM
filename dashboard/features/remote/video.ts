// The Agent's video, as the browser viewer receives it on the
// `meshrmm-video-v1` channel: each message one fragment of an encoded frame
// behind a 56-byte header (agent/protocol/src/video.rs). The channel is
// unordered and retransmits a lost fragment once, so frames are put back
// together here, released in order, and given up when a fragment doesn't
// come; the stream then needs a keyframe. A port of the native viewer's
// FrameReassembler, VideoReceiveState and KeyframeRequests.

const MAGIC = 0x50525646; // "PRVF"
const VERSION = 1;
const KEYFRAME_FLAG = 1;
export const HEADER_BYTES = 56;

export class VideoPacketError extends Error {}

export type VideoPacket = {
  streamId: number;
  frameId: number;
  captureUs: number;
  encodedUs: number;
  sentUs: number;
  keyframe: boolean;
  index: number;
  count: number;
  payload: Uint8Array;
};

export type EncodedFrame = {
  streamId: number;
  frameId: number;
  captureUs: number;
  keyframe: boolean;
  data: Uint8Array;
};

// A u64, which the timestamps and frame IDs are; beyond 2^53 is invalid.
function u64(view: DataView, offset: number) {
  const high = view.getUint32(offset);
  if (high >= 2 ** 21) throw new VideoPacketError("a video packet's counter is out of range");
  return high * 2 ** 32 + view.getUint32(offset + 4);
}

export function parseVideoPacket(bytes: Uint8Array): VideoPacket {
  if (bytes.length < HEADER_BYTES) throw new VideoPacketError("the video packet is shorter than its header");
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint32(0) !== MAGIC) throw new VideoPacketError("the video packet has the wrong magic number");
  if (bytes[4] !== VERSION) throw new VideoPacketError(`unsupported video packet version ${bytes[4]}`);
  if (view.getUint16(6) !== HEADER_BYTES) throw new VideoPacketError("the video packet's header has the wrong length");
  const index = view.getUint16(48);
  const count = view.getUint16(50);
  if (index >= count) throw new VideoPacketError("the video packet's index is past its count");
  if (bytes.length !== HEADER_BYTES + view.getUint16(52)) throw new VideoPacketError("the video packet's length doesn't match its header");
  return {
    streamId: view.getUint32(8),
    frameId: u64(view, 16),
    captureUs: u64(view, 24),
    encodedUs: u64(view, 32),
    sentUs: u64(view, 40),
    keyframe: (bytes[5] & KEYFRAME_FLAG) !== 0,
    index,
    count,
    payload: bytes.subarray(HEADER_BYTES),
  };
}

export type AssemblerConfig = {
  // An incomplete frame is given up this long after its latest fragment.
  staleAfterUs: number;
  // How long a complete frame waits for an older one that is missing or
  // incomplete, from when the first newer frame completed.
  reorderWaitUs: number;
  maxFrameBytes: number;
  maxPackets: number;
  // Frames held at once, incomplete or waiting for an older one, and their
  // bytes.
  maxHeldFrames: number;
  maxHeldBytes: number;
};

const MAX_FRAME_BYTES = 8 * 1024 * 1024;

// The native viewer's: the channel's one retransmission arrives about a
// round trip and three packets late.
export const DEFAULT_ASSEMBLER_CONFIG: AssemblerConfig = {
  staleAfterUs: 250_000,
  reorderWaitUs: 250_000,
  maxFrameBytes: MAX_FRAME_BYTES,
  maxPackets: 1024,
  maxHeldFrames: 32,
  maxHeldBytes: 2 * MAX_FRAME_BYTES,
};

type Pending = {
  complete: false;
  captureUs: number;
  encodedUs: number;
  keyframe: boolean;
  lastPacketUs: number;
  bytes: number;
  received: number;
  fragments: (Uint8Array | null)[];
};

type Complete = { complete: true; frame: EncodedFrame; completedUs: number };

type Held = Pending | Complete;

const heldBytes = (held: Held) => (held.complete ? held.frame.data.length : held.bytes);
const heldKeyframe = (held: Held) => (held.complete ? held.frame.keyframe : held.keyframe);

export type AssemblerStats = {
  completed: number;
  incompleteDropped: number;
  stalePackets: number;
  duplicatePackets: number;
  invalidPackets: number;
};

// Releases a frame as soon as it is complete and the frame before it was
// released, or it is a keyframe. Newer frames wait for a missing or
// incomplete older one at most `reorderWaitUs` after the first of them
// completed, and an incomplete frame at most `staleAfterUs` after its latest
// fragment; then it is given up and they go on after the gap. An incomplete
// keyframe is given up only when its fragments stop.
export class FrameAssembler {
  readonly #config: AssemblerConfig;
  #streamId: number | null = null;
  // The stream before, whose late packets are dropped.
  #previousStreamId: number | null = null;
  // The newest frame released or given up: frames up to it are late.
  #released: number | null = null;
  readonly #held = new Map<number, Held>();
  #heldBytes = 0;
  readonly stats: AssemblerStats = { completed: 0, incompleteDropped: 0, stalePackets: 0, duplicatePackets: 0, invalidPackets: 0 };

  constructor(config: AssemblerConfig = DEFAULT_ASSEMBLER_CONFIG) {
    this.#config = {
      ...config,
      maxHeldFrames: Math.max(config.maxHeldFrames, 1),
      maxHeldBytes: Math.max(config.maxHeldBytes, config.maxFrameBytes),
    };
  }

  // The held frames' IDs, oldest first.
  #ids(): number[] {
    return [...this.#held.keys()].sort((a, b) => a - b);
  }

  // When expire() next gives a frame up, unless packets come first.
  deadlineUs(): number | null {
    const ids = this.#ids();
    if (ids.length === 0) return null;
    let firstCompletedUs: number | null = null;
    for (const held of this.#held.values()) {
      if (held.complete) firstCompletedUs = Math.min(firstCompletedUs ?? Infinity, held.completedUs);
    }
    const head = this.#held.get(ids[0]) as Held;
    if (head.complete) return firstCompletedUs === null ? null : firstCompletedUs + this.#config.reorderWaitUs;
    const staleUs = head.lastPacketUs + this.#config.staleAfterUs;
    if (firstCompletedUs === null || head.keyframe) return staleUs;
    return Math.min(Math.max(firstCompletedUs, head.lastPacketUs) + this.#config.reorderWaitUs, staleUs);
  }

  // Gives up the frames whose wait is over, and returns those this releases.
  expire(nowUs: number): EncodedFrame[] {
    const frames: EncodedFrame[] = [];
    this.#expire(nowUs, frames);
    return frames;
  }

  // Takes a packet, and returns the frames it releases, in order.
  push(packet: VideoPacket, receivedUs: number): EncodedFrame[] {
    const frames: EncodedFrame[] = [];
    const config = this.#config;
    if (packet.count === 0 || packet.count > config.maxPackets || packet.index >= packet.count || packet.payload.length > config.maxFrameBytes) {
      this.stats.invalidPackets += 1;
      return frames;
    }
    if (this.#streamId !== packet.streamId) {
      if (this.#previousStreamId === packet.streamId) {
        this.stats.stalePackets += 1;
        return frames;
      }
      // A new stream starts with a keyframe; the old one's frames can no
      // longer be shown.
      this.#previousStreamId = this.#streamId;
      this.#streamId = packet.streamId;
      this.#released = null;
      this.#held.clear();
      this.#heldBytes = 0;
    }
    this.#expire(receivedUs, frames);
    if (this.#late(packet.frameId)) {
      this.stats.stalePackets += 1;
      return frames;
    }
    if (!this.#held.has(packet.frameId)) {
      if (!this.#makeRoom(packet, 0, frames)) {
        this.stats.stalePackets += 1;
        return frames;
      }
      this.#held.set(packet.frameId, {
        complete: false,
        captureUs: packet.captureUs,
        encodedUs: packet.encodedUs,
        keyframe: packet.keyframe,
        lastPacketUs: receivedUs,
        bytes: 0,
        received: 0,
        fragments: new Array<Uint8Array | null>(packet.count).fill(null),
      });
    }
    let pending = this.#held.get(packet.frameId);
    if (!pending) {
      // Room was made by giving this very frame up.
      this.stats.stalePackets += 1;
      return frames;
    }
    if (pending.complete) {
      this.stats.duplicatePackets += 1;
      return frames;
    }
    if (
      pending.fragments.length !== packet.count
      || pending.captureUs !== packet.captureUs
      || pending.encodedUs !== packet.encodedUs
      || pending.keyframe !== packet.keyframe
      || pending.bytes + packet.payload.length > config.maxFrameBytes
    ) {
      this.#remove(packet.frameId);
      this.stats.invalidPackets += 1;
      this.#release(frames);
      return frames;
    }
    if (pending.fragments[packet.index] !== null) {
      this.stats.duplicatePackets += 1;
      return frames;
    }
    if (!this.#makeRoom(packet, packet.payload.length, frames)) {
      this.stats.stalePackets += 1;
      return frames;
    }
    pending = this.#held.get(packet.frameId);
    if (!pending || pending.complete) {
      this.stats.stalePackets += 1;
      return frames;
    }
    pending.bytes += packet.payload.length;
    pending.received += 1;
    pending.lastPacketUs = receivedUs;
    this.#heldBytes += packet.payload.length;
    pending.fragments[packet.index] = packet.payload;
    if (pending.received !== pending.fragments.length) return frames;
    const data = new Uint8Array(pending.bytes);
    let offset = 0;
    for (const fragment of pending.fragments as Uint8Array[]) {
      data.set(fragment, offset);
      offset += fragment.length;
    }
    this.#held.set(packet.frameId, {
      complete: true,
      frame: { streamId: packet.streamId, frameId: packet.frameId, captureUs: pending.captureUs, keyframe: pending.keyframe, data },
      completedUs: receivedUs,
    });
    this.stats.completed += 1;
    this.#release(frames);
    return frames;
  }

  #late(frameId: number) {
    return this.#released !== null && frameId <= this.#released;
  }

  #remove(frameId: number): Held | undefined {
    const held = this.#held.get(frameId);
    if (!held) return undefined;
    this.#held.delete(frameId);
    this.#heldBytes -= heldBytes(held);
    return held;
  }

  // Makes room for `bytes` more of the packet's frame by giving the oldest
  // frames up, or says to drop the packet instead.
  #makeRoom(packet: VideoPacket, bytes: number, frames: EncodedFrame[]): boolean {
    for (;;) {
      const held = this.#held.has(packet.frameId);
      const framesFull = !held && this.#held.size >= this.#config.maxHeldFrames;
      const bytesFull = this.#heldBytes + bytes > this.#config.maxHeldBytes;
      if (!framesFull && !bytesFull) return true;
      const ids = this.#ids();
      if (ids.length === 0) return true;
      const headId = ids[0];
      if (headId === packet.frameId) {
        // This frame is the oldest held; the newest goes.
        const newestId = ids[ids.length - 1];
        if (newestId === headId) return true;
        const removed = this.#remove(newestId);
        if (removed && !removed.complete) this.stats.incompleteDropped += 1;
        continue;
      }
      const head = this.#held.get(headId) as Held;
      // The frames after an incomplete keyframe can't be decoded without it.
      if (heldKeyframe(head) && !head.complete && !packet.keyframe) return false;
      this.#giveUpHead(frames);
      if (this.#late(packet.frameId)) return false;
    }
  }

  #expire(nowUs: number, frames: EncodedFrame[]) {
    for (let deadline = this.deadlineUs(); deadline !== null && nowUs >= deadline; deadline = this.deadlineUs()) {
      this.#giveUpHead(frames);
    }
  }

  // Gives up the oldest frame if it is incomplete, or the missing frames
  // before it if it is complete, and releases what follows.
  #giveUpHead(frames: EncodedFrame[]) {
    const ids = this.#ids();
    if (ids.length === 0) return;
    const headId = ids[0];
    const head = this.#remove(headId) as Held;
    if (head.complete) frames.push(head.frame);
    else this.stats.incompleteDropped += 1;
    this.#released = headId;
    this.#release(frames);
  }

  // Releases the frames that can go, in order: a complete frame after the
  // released one, or a complete keyframe, which makes the frames before it
  // unnecessary.
  #release(frames: EncodedFrame[]) {
    for (;;) {
      const ids = this.#ids();
      if (ids.length === 0) return;
      const headId = ids[0];
      const head = this.#held.get(headId) as Held;
      const next = this.#released !== null && headId === this.#released + 1;
      if (head.complete && (next || head.frame.keyframe)) {
        this.#remove(headId);
        this.#released = headId;
        frames.push(head.frame);
        continue;
      }
      const keyframeId = ids.find((id) => {
        const held = this.#held.get(id) as Held;
        return held.complete && held.frame.keyframe;
      });
      if (keyframeId === undefined) return;
      // Superseded: not lost, since the keyframe doesn't need them.
      for (const id of ids) {
        if (id >= keyframeId) break;
        this.#remove(id);
      }
    }
  }
}

// What a packet or the recovery poll gave the viewer.
export type Received = { frames: EncodedFrame[]; requestKeyframe: boolean };

// The frames to decode: after a frame is lost, the deltas until the next
// keyframe are dropped, and a keyframe is asked for.
export class VideoReceiver {
  readonly assembler: FrameAssembler;
  #streamId: number | null = null;
  #lastAccepted: number | null = null;
  #waitingForKeyframe = true;

  constructor(config?: AssemblerConfig) {
    this.assembler = new FrameAssembler(config);
  }

  get streamId() {
    return this.#streamId;
  }

  // The decoder failed or fell behind: nothing decodes until a keyframe.
  markLoss() {
    this.#waitingForKeyframe = true;
  }

  receive(packet: VideoPacket, nowUs: number): Received {
    this.#observe(packet.streamId);
    const before = this.assembler.stats.incompleteDropped;
    return this.#accept(this.assembler.push(packet, nowUs), before);
  }

  // Gives up frames whose wait is over: the last packet of a burst can be
  // lost on a still desktop.
  poll(nowUs: number): Received {
    const before = this.assembler.stats.incompleteDropped;
    return this.#accept(this.assembler.expire(nowUs), before);
  }

  #observe(streamId: number) {
    if (this.#streamId !== streamId) {
      this.#streamId = streamId;
      this.#lastAccepted = null;
      this.#waitingForKeyframe = true;
    }
  }

  #accept(released: EncodedFrame[], incompleteBefore: number): Received {
    let requestKeyframe = false;
    if (this.assembler.stats.incompleteDropped > incompleteBefore) {
      this.#waitingForKeyframe = true;
      requestKeyframe = true;
    }
    const frames: EncodedFrame[] = [];
    for (const frame of released) {
      this.#observe(frame.streamId);
      if (this.#lastAccepted !== null && frame.frameId !== this.#lastAccepted + 1 && !frame.keyframe) {
        this.#waitingForKeyframe = true;
      }
      if (frame.keyframe) {
        this.#waitingForKeyframe = false;
      } else if (this.#waitingForKeyframe) {
        requestKeyframe = true;
        continue;
      }
      this.#lastAccepted = frame.frameId;
      frames.push(frame);
    }
    return { frames, requestKeyframe };
  }
}

// The least time between two requests for a stream's keyframe, and how long
// one may go unanswered before it is sent again: a keyframe is a stream's
// largest frame, so each needless one adds to the congestion that often
// caused the loss.
export const KEYFRAME_MIN_INTERVAL_US = 250_000;
export const KEYFRAME_RETRY_AFTER_US = 1_000_000;

export class KeyframeRequests {
  #streamId: number | null = null;
  #lastSentUs: number | null = null;
  // A request was sent and no keyframe has arrived since.
  #outstanding = false;
  // A keyframe is needed and none has arrived since.
  #wanted = false;

  // Notes that the stream needs a keyframe, and says whether to ask now.
  request(streamId: number, nowUs: number): boolean {
    if (this.#streamId !== streamId) {
      this.#streamId = streamId;
      this.#lastSentUs = null;
      this.#outstanding = false;
    }
    this.#wanted = true;
    return this.#due(nowUs);
  }

  // The stream to ask again for, once a waiting or unanswered request is due.
  poll(nowUs: number): number | null {
    return this.#wanted && this.#due(nowUs) ? this.#streamId : null;
  }

  keyframeArrived(streamId: number) {
    if (this.#streamId === streamId) {
      this.#wanted = false;
      this.#outstanding = false;
    }
  }

  // Forgets the requests, as when the video pauses: no keyframe is coming.
  reset() {
    this.#streamId = null;
    this.#lastSentUs = null;
    this.#outstanding = false;
    this.#wanted = false;
  }

  #due(nowUs: number) {
    const wait = this.#outstanding ? KEYFRAME_RETRY_AFTER_US : KEYFRAME_MIN_INTERVAL_US;
    if (this.#lastSentUs !== null && nowUs - this.#lastSentUs < wait) return false;
    this.#lastSentUs = nowUs;
    this.#outstanding = true;
    return true;
  }
}

// The NAL units of an Annex B access unit, without their start codes.
export function annexBUnits(data: Uint8Array): Uint8Array[] {
  const starts: { at: number; prefix: number }[] = [];
  for (let index = 0; index + 3 <= data.length; index += 1) {
    if (data[index] !== 0 || data[index + 1] !== 0) continue;
    if (data[index + 2] === 1) {
      starts.push({ at: index, prefix: 3 });
      index += 2;
    } else if (data[index + 2] === 0 && data[index + 3] === 1) {
      starts.push({ at: index, prefix: 4 });
      index += 3;
    }
  }
  return starts
    .map(({ at, prefix }, position) => data.subarray(at + prefix, position + 1 < starts.length ? starts[position + 1].at : data.length))
    .filter((unit) => unit.length > 0);
}

const hexByte = (value: number) => value.toString(16).padStart(2, "0");

// The WebCodecs codec string for an H.264 keyframe, from its sequence
// parameter set: `avc1.` then the profile, constraint flags and level, or
// null when the frame has none.
export function h264CodecString(data: Uint8Array): string | null {
  const sps = annexBUnits(data).find((unit) => (unit[0] & 0x1f) === 7 && unit.length >= 4);
  return sps ? `avc1.${hexByte(sps[1])}${hexByte(sps[2])}${hexByte(sps[3])}` : null;
}
