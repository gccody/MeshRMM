// Shows the device's video: decodes its H.264 frames with WebCodecs and
// draws each on the page's canvas as soon as it is decoded, which is the
// lowest latency a page has. A decoder that breaks is replaced at the next
// keyframe; one that can't decode the stream at all ends the session.
import { type EncodedFrame, h264CodecString } from "./video.ts";

export type PresenterEvents = {
  // The first frame of the attempt, and any frame of another size.
  onSize: (width: number, height: number) => void;
  // The decoder needs a keyframe to go on.
  onNeedKeyframe: () => void;
  // The browser can't show this video.
  onUnsupported: (message: string) => void;
  // Decoding keeps failing.
  onFailed: (message: string) => void;
};

// Frames waiting to decode beyond which the decoder has fallen behind, and
// starts again from a keyframe rather than show ever older frames.
const MAX_DECODE_QUEUE = 24;
// Decoder errors within a minute before the session gives up on it.
const MAX_ERRORS = 5;

export class VideoPresenter {
  readonly #events: PresenterEvents;
  #canvas: HTMLCanvasElement | null = null;
  #context: CanvasRenderingContext2D | null = null;
  #decoder: VideoDecoder | null = null;
  // What the decoder was configured for: the codec, and the stream.
  #codec: string | null = null;
  #streamId: number | null = null;
  #width = 0;
  #height = 0;
  #errors: number[] = [];
  #closed = false;
  #presented = false;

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

  decode(frame: EncodedFrame) {
    if (this.#closed) return;
    if (frame.keyframe) {
      const codec = h264CodecString(frame.data);
      if (!codec) {
        this.#events.onNeedKeyframe();
        return;
      }
      if (!this.#configure(codec, frame.streamId)) return;
    } else if (!this.#decoder || this.#decoder.state !== "configured" || this.#streamId !== frame.streamId) {
      // Nothing decodes before the stream's keyframe.
      this.#events.onNeedKeyframe();
      return;
    }
    const decoder = this.#decoder;
    if (!decoder) return;
    if (decoder.decodeQueueSize > MAX_DECODE_QUEUE) {
      this.#restart();
      return;
    }
    try {
      decoder.decode(new EncodedVideoChunk({ type: frame.keyframe ? "key" : "delta", timestamp: frame.captureUs, data: frame.data }));
    } catch (error) {
      this.#failed(error);
    }
  }

  // Forgets the stream, as when the video pauses: the next starts afresh.
  reset() {
    if (this.#decoder?.state === "configured") this.#decoder.reset();
    this.#codec = null;
    this.#streamId = null;
  }

  close() {
    this.#closed = true;
    if (this.#decoder && this.#decoder.state !== "closed") this.#decoder.close();
    this.#decoder = null;
  }

  #configure(codec: string, streamId: number): boolean {
    if (this.#decoder?.state === "configured" && this.#codec === codec && this.#streamId === streamId) return true;
    if (!this.#decoder || this.#decoder.state === "closed") {
      this.#decoder = new VideoDecoder({ output: (frame) => this.#draw(frame), error: (error) => this.#failed(error) });
    }
    try {
      // No description: the frames are Annex B, with their parameter sets.
      this.#decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
    } catch (error) {
      this.#unsupported(codec, error);
      return false;
    }
    this.#codec = codec;
    this.#streamId = streamId;
    return true;
  }

  #draw(frame: VideoFrame) {
    try {
      if (this.#closed) return;
      const width = frame.displayWidth;
      const height = frame.displayHeight;
      if (width !== this.#width || height !== this.#height || !this.#presented) {
        this.#width = width;
        this.#height = height;
        if (this.#canvas) {
          this.#canvas.width = width;
          this.#canvas.height = height;
        }
        this.#presented = true;
        this.#events.onSize(width, height);
      }
      this.#context?.drawImage(frame, 0, 0, width, height);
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
    this.#events.onNeedKeyframe();
  }

  #failed(error: unknown) {
    if (this.#closed) return;
    const codec = this.#codec;
    if (error instanceof DOMException && error.name === "NotSupportedError" && codec) {
      this.#unsupported(codec, error);
      return;
    }
    const now = performance.now();
    this.#errors = [...this.#errors.filter((at) => now - at < 60_000), now];
    if (this.#errors.length >= MAX_ERRORS) {
      this.close();
      this.#events.onFailed(`The browser couldn’t decode the device’s video: ${error instanceof Error ? error.message : String(error)}`);
      return;
    }
    this.#restart();
  }

  #unsupported(codec: string, error: unknown) {
    this.close();
    const detail = error instanceof Error && error.message ? ` (${error.message})` : "";
    this.#events.onUnsupported(`This browser can’t decode the device’s video, H.264 ${codec}${detail}. Try another browser, or the MeshRMM Remote app.`);
  }
}
