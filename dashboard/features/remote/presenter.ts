// Shows the device's video: decodes its H.264 or H.265 frames with
// WebCodecs. Draw immediately unless newer frames are waiting and the
// decoder has fallen behind. A decoder that breaks is replaced
// at the next keyframe. A profile the browser turns out not to decode is
// given back to the Agent, which falls back to another, down to H.264 4:2:0;
// a browser that can't decode that ends the session.
import { codecString, profileLabel, sameProfile } from "./codec.ts";
import type { FrameTiming } from "./latency.ts";
import type { VideoFormat, VideoProfile } from "./protocol.ts";
import type { EncodedFrame } from "./video.ts";

export type PresenterEvents = {
  // The first frame of the attempt, and any frame of another size.
  onSize: (width: number, height: number) => void;
  // A frame was drawn.
  onDrawn: (timing: FrameTiming) => void;
  // The decoder needs a keyframe to go on.
  onNeedKeyframe: () => void;
  // The browser can't decode `profile`: the Agent should send another.
  onProfileRejected: (profile: VideoProfile, reason: string) => void;
  // The browser can't show this video.
  onUnsupported: (message: string) => void;
  // Decoding keeps failing.
  onFailed: (message: string) => void;
};

export type PresenterStats = { codec: string | null; decoded: number; drawn: number; skipped: number; restarts: number; queue: number };

// Frames waiting to decode beyond which the decoder has fallen behind, and
// starts again from a keyframe rather than show ever older frames.
const MAX_DECODE_QUEUE = 24;
// Decoder errors within a minute before the session gives up on it.
const MAX_ERRORS = 5;

const BASE_PROFILE: VideoProfile = { codec: "H264", chroma: "Yuv420" };

export const profileOf = (format: VideoFormat): VideoProfile => ({ codec: format.codec, chroma: format.pixel_format === "Ayuv" ? "Yuv444" : "Yuv420" });

const nowUs = () => performance.now() * 1_000;

const detail = (error: unknown) => (error instanceof Error && error.message ? error.message : String(error));

export class VideoPresenter {
  readonly #events: PresenterEvents;
  #canvas: HTMLCanvasElement | null = null;
  #context: CanvasRenderingContext2D | null = null;
  #decoder: VideoDecoder | null = null;
  // What the decoder was configured for: the codec, and the stream.
  #codec: string | null = null;
  #profile: VideoProfile | null = null;
  #streamId: number | null = null;
  // A stream whose profile was given back; its frames are dropped.
  #rejectedStream: number | null = null;
  #width = 0;
  #height = 0;
  // The frames the decoder has, by the timestamp their picture comes with.
  readonly #decoding = new Map<number, Pick<FrameTiming, "frame" | "receivedUs">>();
  #errors: number[] = [];
  #closed = false;
  #presented = false;
  #lastDrawUs: number | null = null;
  readonly stats: PresenterStats = { codec: null, decoded: 0, drawn: 0, skipped: 0, restarts: 0, queue: 0 };

  constructor(events: PresenterEvents) {
    this.#events = events;
  }

  // Whether a frame has been decoded since the presenter started.
  get presented() {
    return this.#presented;
  }

  get size(): { width: number; height: number } | null {
    return this.#width > 0 ? { width: this.#width, height: this.#height } : null;
  }

  attach(canvas: HTMLCanvasElement | null) {
    this.#canvas = canvas;
    this.#context = canvas?.getContext("2d", { alpha: false, desynchronized: true }) ?? null;
    if (canvas && this.#width > 0) {
      canvas.width = this.#width;
      canvas.height = this.#height;
    }
  }

  // Decodes a frame of a stream in `format`.
  decode(frame: EncodedFrame, format: VideoFormat) {
    if (this.#closed || frame.streamId === this.#rejectedStream) return;
    if (frame.keyframe) {
      const codec = codecString(format.codec, frame.data);
      if (!codec) {
        this.#events.onNeedKeyframe();
        return;
      }
      if (!this.#configure(codec, profileOf(format), frame.streamId)) return;
    } else if (!this.#decoder || this.#decoder.state !== "configured" || this.#streamId !== frame.streamId) {
      // Nothing decodes before the stream's keyframe.
      this.#events.onNeedKeyframe();
      return;
    }
    const decoder = this.#decoder;
    if (!decoder) return;
    this.stats.queue = decoder.decodeQueueSize;
    if (decoder.decodeQueueSize > MAX_DECODE_QUEUE) {
      this.#restart();
      return;
    }
    const { captureUs, encodedUs, sentUs } = frame;
    this.#decoding.set(captureUs, { frame: { captureUs, encodedUs, sentUs }, receivedUs: nowUs() });
    try {
      decoder.decode(new EncodedVideoChunk({ type: frame.keyframe ? "key" : "delta", timestamp: frame.captureUs, data: frame.data }));
    } catch (error) {
      this.#failed(error);
    }
  }

  // Forgets the stream, as when the video pauses: the next starts afresh.
  reset() {
    if (this.#decoder?.state === "configured") this.#decoder.reset();
    this.#lastDrawUs = null;
    this.#decoding.clear();
    this.#codec = null;
    this.#streamId = null;
  }

  close() {
    this.#closed = true;
    if (this.#decoder && this.#decoder.state !== "closed") this.#decoder.close();
    this.#decoder = null;
  }

  #configure(codec: string, profile: VideoProfile, streamId: number): boolean {
    if (this.#decoder?.state === "configured" && this.#codec === codec && this.#streamId === streamId) return true;
    // A display switch supersedes queued pictures from the previous
    // stream, including a switch to another monitor of the same size.
    this.reset();
    if (!this.#decoder || this.#decoder.state === "closed") {
      const decoder: VideoDecoder = new VideoDecoder({ output: (frame) => this.#draw(frame, decoder), error: (error) => this.#failed(error, decoder) });
      this.#decoder = decoder;
    }
    try {
      // No description: the frames are Annex B, with their parameter sets.
      this.#decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
    } catch (error) {
      this.#cannotDecode(codec, profile, streamId, error);
      return false;
    }
    this.#codec = codec;
    this.#profile = profile;
    this.#streamId = streamId;
    this.stats.codec = codec;
    return true;
  }

  // The times of the frame `timestamp` came from. Pictures come in order, so
  // the frames before it have none coming.
  #decoded(timestamp: number) {
    const timing = this.#decoding.get(timestamp);
    if (!timing) return null;
    for (const captureUs of this.#decoding.keys()) {
      this.#decoding.delete(captureUs);
      if (captureUs === timestamp) break;
    }
    return timing;
  }

  #draw(frame: VideoFrame, decoder: VideoDecoder) {
    try {
      if (this.#closed || decoder !== this.#decoder) return;
      const decodedUs = nowUs();
      const timing = this.#decoded(frame.timestamp);
      if (!timing) return;
      this.stats.decoded += 1;
      const width = frame.displayWidth;
      const height = frame.displayHeight;
      const resize = width !== this.#width || height !== this.#height || !this.#presented;
      // Under load a large canvas copy can cost more than a frame. Keep
      // decoding every reference picture, but skip painting a late one if
      // a newer picture is queued. Never skip the first, last or resized
      // picture, or let a continuous backlog starve the display.
      if (!resize && this.#lastDrawUs !== null && this.#decoding.size > 0 &&
          decodedUs - timing.receivedUs > 32_000 && decodedUs - this.#lastDrawUs < 50_000) {
        this.stats.skipped += 1;
        return;
      }
      if (resize) {
        this.#width = width;
        this.#height = height;
        if (this.#canvas) {
          this.#canvas.width = width;
          this.#canvas.height = height;
        }
        this.#presented = true;
        this.#events.onSize(width, height);
      }
      if (this.#context) {
        this.#context.drawImage(frame, 0, 0, width, height);
        this.stats.drawn += 1;
        this.#lastDrawUs = nowUs();
        this.#events.onDrawn({ ...timing, decodedUs, drawnUs: this.#lastDrawUs });
      }
    } finally {
      frame.close();
    }
  }

  // The decoder is behind or broken: start again from a keyframe.
  #restart() {
    if (this.#decoder && this.#decoder.state !== "closed") this.#decoder.close();
    this.#decoder = null;
    this.#codec = null;
    this.#streamId = null;
    this.#decoding.clear();
    this.stats.restarts += 1;
    this.#events.onNeedKeyframe();
  }

  #failed(error: unknown, decoder: VideoDecoder | null = this.#decoder) {
    if (this.#closed || decoder !== this.#decoder) return;
    const codec = this.#codec;
    const profile = this.#profile;
    const streamId = this.#streamId;
    if (error instanceof DOMException && error.name === "NotSupportedError" && codec && profile && streamId !== null) {
      this.#cannotDecode(codec, profile, streamId, error);
      return;
    }
    const now = performance.now();
    this.#errors = [...this.#errors.filter((at) => now - at < 60_000), now];
    if (this.#errors.length >= MAX_ERRORS) {
      this.#errors = [];
      if (profile && streamId !== null && !sameProfile(profile, BASE_PROFILE)) {
        this.#reject(profile, streamId, `the browser kept failing to decode it: ${detail(error)}`);
        return;
      }
      this.close();
      this.#events.onFailed(`The browser couldn’t decode the device’s video: ${detail(error)}`);
      return;
    }
    this.#restart();
  }

  #cannotDecode(codec: string, profile: VideoProfile, streamId: number, error: unknown) {
    if (!sameProfile(profile, BASE_PROFILE)) {
      this.#reject(profile, streamId, `the browser can’t decode ${codec}: ${detail(error)}`);
      return;
    }
    this.close();
    const why = error instanceof Error && error.message ? ` (${error.message})` : "";
    this.#events.onUnsupported(`This browser can’t decode the device’s video, ${profileLabel(profile)} ${codec}${why}. Try another browser, or the MeshRMM Remote app.`);
  }

  // Gives the profile back: its stream shows nothing more, and the Agent
  // starts another.
  #reject(profile: VideoProfile, streamId: number, reason: string) {
    if (this.#decoder && this.#decoder.state !== "closed") this.#decoder.close();
    this.#decoder = null;
    this.#codec = null;
    this.#profile = null;
    this.#streamId = null;
    this.#decoding.clear();
    this.#rejectedStream = streamId;
    this.#events.onProfileRejected(profile, reason);
  }
}
