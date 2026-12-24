// Recording the session's video, as the native viewer does
// (remote/src/recording.rs): the frames the Agent sends, written as they
// come into Matroska, without decoding or encoding them again. Each stream
// gets its own part, starting at a keyframe. A stream is known by its
// connection as well as its ID: the Agent numbers streams afresh on each
// connection, and a device that restarted starts its capture clock over.
// The parts are held in the site's storage, or in memory, and downloaded
// when the recording stops: one part as an .mkv file, several as a ZIP of
// them.
import { matroskaCluster, matroskaHeader } from "./matroska.ts";
import type { VideoFormat } from "./protocol.ts";
import { downloadBlob, MEMORY_LIMIT_BYTES, openStage, type Stage, type StagedFile } from "./save.ts";
import { mebibytes } from "./transfer.ts";
import type { EncodedFrame } from "./video.ts";
import { Crc32, zipBlob, type ZipItem } from "./zip.ts";

// How much video may wait for the storage: ten seconds, and four times what
// that is at the highest bitrate, for bursts of keyframes.
const QUEUE_BYTES = 64 * 1024 ** 2;
const QUEUE_MS = 10_000;

type Queued = { frame: EncodedFrame; format: VideoFormat; connection: number; at: number };

type Part = { name: string; file: StagedFile; crc: Crc32; connection: number; streamId: number; originUs: number };

// What a recording lost because writing fell behind.
type Loss = { gaps: number; frames: number; ms: number };

export type RecorderOptions = {
  // Asks the device for a keyframe of the stream, to start a part or
  // resume after a gap.
  requestKeyframe: (streamId: number) => void;
  onChange: () => void;
  now?: () => number;
};

// A name that is a valid file name everywhere.
export const safeName = (text: string) =>
  text
    // eslint-disable-next-line no-control-regex
    .replace(/[\u0000-\u001f<>:"/\\|?*]+/gu, " ")
    .replace(/\s+/gu, " ")
    .trim()
    .replace(/[. ]+$/u, "") || "device";

const stamp = (at: Date) => {
  const two = (value: number) => String(value).padStart(2, "0");
  return `${at.getFullYear()}-${two(at.getMonth() + 1)}-${two(at.getDate())} ${two(at.getHours())}.${two(at.getMinutes())}.${two(at.getSeconds())}`;
};

export const recordingName = (device: string, at: Date) => `MeshRMM ${safeName(device)} ${stamp(at)}`;

export function lossText(loss: Loss): string {
  if (loss.gaps === 0) return "";
  const times = loss.gaps === 1 ? "once" : `${loss.gaps} times`;
  return `Writing fell behind ${times}, so about ${(loss.ms / 1000).toFixed(1)} seconds of video (${loss.frames} frames) are missing from the recording. `;
}

// How a recording ended: a problem when video is missing from it or none
// was saved.
export type RecordingOutcome = { text: string; problem: boolean };

export class Recorder {
  readonly #options: RecorderOptions;
  #stage: Stage | null = null;
  #name = "";
  readonly #parts: Part[] = [];
  #current: Part | null = null;
  readonly #queue: Queued[] = [];
  #queuedBytes = 0;
  #gap: { since: number; keyframeRequested: boolean } | null = null;
  #loss: Loss = { gaps: 0, frames: 0, ms: 0 };
  #written = 0;
  #writing: Promise<void> | null = null;
  #failure: string | null = null;
  #startedAt: number | null = null;
  #starting = false;
  // Stopped, and writing what was queued before it downloads.
  #stopping = false;

  constructor(options: RecorderOptions) {
    this.#options = options;
  }

  get active() {
    return this.#stage !== null && !this.#stopping;
  }

  get startedAt() {
    return this.#startedAt;
  }

  get bytes() {
    return this.#written;
  }

  #now() {
    return this.#options.now?.() ?? Date.now();
  }

  async start(device: string) {
    if (this.#stage || this.#starting) return;
    this.#starting = true;
    let stage: Stage;
    try {
      stage = await openStage();
    } finally {
      this.#starting = false;
    }
    this.#stage = stage;
    this.#name = recordingName(device, new Date(this.#now()));
    this.#parts.length = 0;
    this.#current = null;
    this.#queue.length = 0;
    this.#queuedBytes = 0;
    this.#gap = null;
    this.#loss = { gaps: 0, frames: 0, ms: 0 };
    this.#written = 0;
    this.#failure = null;
    this.#startedAt = this.#now();
    this.#options.onChange();
  }

  // Whether `bytes` more fit in the queue; an empty queue takes any frame.
  #fits(bytes: number, limitBytes: number, limitMs: number, now: number) {
    const oldest = this.#queue[0];
    return !oldest || (this.#queuedBytes + bytes <= limitBytes && now - oldest.at < limitMs);
  }

  // Queues a frame of the stream as it arrives over the session's
  // connection numbered `connection`. When writing falls behind, frames are
  // left out until a keyframe fits, as frames whose references are missing
  // can't be decoded.
  frame(frame: EncodedFrame, format: VideoFormat, connection: number) {
    if (!this.active || this.#failure) return;
    const now = this.#now();
    const fits = this.#fits(frame.data.length, QUEUE_BYTES, QUEUE_MS, now);
    if (fits && (!this.#gap || frame.keyframe)) {
      if (this.#gap) {
        this.#loss.ms += now - this.#gap.since;
        this.#gap = null;
      }
      this.#queue.push({ frame, format, connection, at: now });
      this.#queuedBytes += frame.data.length;
      this.#writing ??= this.#write();
      return;
    }
    if (!this.#gap) this.#loss.gaps += 1;
    this.#loss.frames += 1;
    const gap = (this.#gap ??= { since: now, keyframeRequested: false });
    if (frame.keyframe) gap.keyframeRequested = false;
    // Asks only once writing is catching up, so storage that stays stuck
    // costs the session's video no extra keyframes.
    if (!gap.keyframeRequested && this.#fits(0, QUEUE_BYTES / 2, QUEUE_MS / 2, now)) {
      gap.keyframeRequested = true;
      this.#options.requestKeyframe(frame.streamId);
    }
  }

  async #write() {
    try {
      for (let queued = this.#queue.shift(); queued; queued = this.#queue.shift()) {
        this.#queuedBytes -= queued.frame.data.length;
        await this.#writeFrame(queued);
      }
    } catch (error) {
      this.#failure = error instanceof Error ? error.message : String(error);
      this.#queue.length = 0;
      this.#queuedBytes = 0;
      this.#options.onChange();
    } finally {
      this.#writing = null;
    }
  }

  async #put(part: Part, data: Uint8Array) {
    if (this.#stage?.memory && this.#written + data.length > MEMORY_LIMIT_BYTES) {
      throw new Error(`this browser holds a recording in memory, and it reached ${mebibytes(MEMORY_LIMIT_BYTES)}`);
    }
    part.crc.update(data);
    await part.file.write(data);
    this.#written += data.length;
  }

  async #writeFrame({ frame, format, connection }: Queued) {
    const stage = this.#stage;
    if (!stage) return;
    let part = this.#current;
    if (!part || part.connection !== connection || part.streamId !== frame.streamId) {
      // A part starts at its stream's keyframe, with the stream's own codec
      // header and time origin.
      if (!frame.keyframe) return;
      const header = matroskaHeader(format, frame.data);
      const number = this.#parts.length + 1;
      part = {
        name: `${this.#name} part ${number}.mkv`,
        file: await stage.file(`${number}`),
        crc: new Crc32(),
        connection,
        streamId: frame.streamId,
        originUs: frame.captureUs,
      };
      this.#parts.push(part);
      this.#current = part;
      await this.#put(part, header);
    }
    await this.#put(part, matroskaCluster(frame.data, frame.keyframe, (frame.captureUs - part.originUs) / 1000));
  }

  // Stops recording and downloads what it holds. Returns what to tell the
  // technician, or null when it wasn't recording.
  async stop(): Promise<RecordingOutcome | null> {
    const stage = this.#stage;
    if (!stage || this.#stopping) return null;
    this.#stopping = true;
    try {
      return await this.#finish(stage);
    } finally {
      this.#stage = null;
      this.#stopping = false;
      this.#options.onChange();
    }
  }

  async #finish(stage: Stage): Promise<RecordingOutcome> {
    if (this.#gap) {
      this.#loss.ms += this.#now() - this.#gap.since;
      this.#gap = null;
    }
    this.#options.onChange();
    // The rest of the queue is written first; a failure stops it.
    while (this.#writing) await this.#writing;
    const items: ZipItem[] = [];
    let closing: string | null = null;
    for (const part of this.#parts) {
      try {
        items.push({ path: part.name, data: await part.file.close(), crc: part.crc.value });
      } catch (error) {
        closing ??= error instanceof Error ? error.message : String(error);
      }
    }
    this.#parts.length = 0;
    this.#current = null;
    const failure = this.#failure ?? closing;
    const loss = lossText(this.#loss);
    if (items.length === 0) {
      await stage.discard();
      return { text: `${loss}${failure ? `Recording stopped: ${failure}. No video was saved.` : "Recording stopped before any video was received; no file saved."}`, problem: true };
    }
    stage.downloading();
    let name: string;
    if (items.length === 1) {
      name = `${this.#name}.mkv`;
      downloadBlob(items[0].data as Blob, name);
    } else {
      name = `${this.#name}.zip`;
      downloadBlob(zipBlob(items), name);
    }
    if (failure) return { text: `${loss}Recording stopped: ${failure}. The video recorded until then was downloaded as “${name}”.`, problem: true };
    return { text: `${loss}Recording downloaded as “${name}”.`, problem: loss !== "" };
  }

  // Writing failed while recording: stopping saves what was written.
  get failed(): boolean {
    return this.#failure !== null && this.active;
  }
}
