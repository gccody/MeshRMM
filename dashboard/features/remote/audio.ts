// The device's sound, played in the page (crates/audio). The Agent sends
// 20 ms Opus frames, 48 kHz stereo, each after a sequence number, where the
// browser can decode Opus, and PCM16 packets otherwise. Both channels are
// unreliable: a lost packet never comes.
//
// Each packet becomes an AudioBuffer scheduled right after the one before,
// a little ahead of the output (the lead). The lead starts at 50 ms, grows
// after an underrun and shrinks while it goes unused, like the native
// viewer's jitter buffer. The two sound cards' clocks differ slightly, so
// packets play up to 0.2% faster or slower to keep the lead steady: far
// below an audible change of pitch.
import type { AudioFormat } from "./protocol.ts";

const PCM_HEADER = 6;
const MAX_PCM_PACKET = 16_000;
const MAX_OPUS_PAYLOAD = 1275;
export const OPUS_RATE = 48_000;
const OPUS_CHANNELS = 2;
const OPUS_FRAME_US = 20_000;
// Up to this many lost Opus packets are covered by silence; a larger jump
// means the Agent started a new stream.
const MAX_CONCEALED = 5;

const START_LEAD = 0.05;
const MIN_LEAD = 0.04;
const MAX_LEAD = 0.15;
const UNDERRUN_STEP = 0.02;
const SHAVE_STEP = 0.005;
// The lead comes down after this long with this much of it unused.
const QUIET_SECONDS = 10;
const SPARE = 0.015;
// Further ahead than this past the lead, a packet is dropped.
const OVERFLOW = 0.04;
// The average lead's time constant, the dead band around the target, and
// the speed change per second of error with its limit.
const AVERAGE_SECONDS = 0.5;
const DEADBAND = 0.002;
const STRETCH_PER_SECOND = 0.1;
const MAX_STRETCH = 0.002;

export type PcmPacket = { rate: number; channels: number; frames: number; planes: Float32Array<ArrayBuffer>[] };

// A PCM16 packet: [rate u32 LE][channels u16 LE][interleaved i16 LE samples].
export function parsePcm(bytes: Uint8Array): PcmPacket | null {
  if (bytes.length <= PCM_HEADER || bytes.length > MAX_PCM_PACKET) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const rate = view.getUint32(0, true);
  const channels = view.getUint16(4, true);
  if (rate < 8_000 || rate > 192_000 || channels < 1 || channels > 8 || (bytes.length - PCM_HEADER) % (channels * 2) !== 0) return null;
  const frames = (bytes.length - PCM_HEADER) / (channels * 2);
  const planes = Array.from({ length: channels }, () => new Float32Array(frames));
  for (let frame = 0; frame < frames; frame += 1) {
    for (let channel = 0; channel < channels; channel += 1) {
      planes[channel][frame] = view.getInt16(PCM_HEADER + (frame * channels + channel) * 2, true) / 32_768;
    }
  }
  return { rate, channels, frames, planes };
}

// An Opus packet: [sequence u16 LE][one Opus packet].
export function parseOpus(bytes: Uint8Array): { sequence: number; payload: Uint8Array } | null {
  if (bytes.length < 3 || bytes.length > 2 + MAX_OPUS_PAYLOAD) return null;
  return { sequence: bytes[0] | (bytes[1] << 8), payload: bytes.subarray(2) };
}

// Places Opus packets in time by their sequence numbers: lost packets leave
// a gap of their length, and a new stream starts the decoder over.
export class OpusTimeline {
  #expected: number | null = null;
  #frame = 0;

  // The packet's timestamp in microseconds and whether the decoder starts
  // over, or null for a packet older than one already played.
  next(sequence: number): { timestamp: number; reset: boolean } | null {
    let reset = this.#expected === null;
    if (this.#expected !== null) {
      const missing = (sequence - this.#expected) & 0xffff;
      if (missing > 0x7fff) return null;
      if (missing > MAX_CONCEALED) {
        reset = true;
        // A new stream plays after the old one, however long the gap was.
        this.#frame += 1;
      } else {
        this.#frame += missing;
      }
    }
    this.#expected = (sequence + 1) & 0xffff;
    const timestamp = this.#frame * OPUS_FRAME_US;
    this.#frame += 1;
    return { timestamp, reset };
  }
}

export type PlayoutStats = { leadMs: number; targetMs: number; underruns: number; dropped: number };

// When each packet plays, in seconds on the output's clock.
export class Playout {
  // When the next packet starts, or null before playback (re)starts.
  #next: number | null = null;
  #target = START_LEAD;
  #average = START_LEAD;
  #lastAt = 0;
  // When the target last changed, and the lowest lead since.
  #since = 0;
  #low = Infinity;
  #underruns = 0;
  #dropped = 0;

  // Schedules a packet that lasts `duration` seconds and follows the one
  // before after `gap` seconds of silence. Returns when it starts and its
  // speed, or null to drop it.
  schedule(now: number, duration: number, gap = 0): { at: number; rate: number } | null {
    let next = this.#next;
    if (next !== null && next + gap < now + 0.002) {
      // Ran dry: the network or the device stalled. Starts again a lead
      // ahead, a longer one if a longer lead would have covered it.
      if (now - next < MAX_LEAD) this.#target = Math.min(MAX_LEAD, this.#target + UNDERRUN_STEP);
      this.#underruns += 1;
      this.#settle(now);
      next = null;
    }
    if (next === null) {
      this.#next = now + this.#target;
      this.#average = this.#target;
      this.#lastAt = now;
      return this.#play(now, this.#next, duration, 1);
    }
    const start = next + gap;
    const lead = start - now;
    if (lead > this.#target + OVERFLOW) {
      this.#dropped += 1;
      return null;
    }
    const elapsed = Math.max(0, now - this.#lastAt);
    this.#lastAt = now;
    this.#average += (lead - this.#average) * (1 - Math.exp(-elapsed / AVERAGE_SECONDS));
    this.#low = Math.min(this.#low, lead);
    if (now - this.#since >= QUIET_SECONDS) {
      if (this.#low >= SPARE && this.#target > MIN_LEAD) this.#target = Math.max(MIN_LEAD, this.#target - SHAVE_STEP);
      this.#settle(now);
    }
    const error = this.#average - this.#target;
    const beyond = Math.max(0, Math.abs(error) - DEADBAND) * Math.sign(error);
    // Ahead of the target plays faster, which brings the lead down.
    const rate = 1 + Math.max(-MAX_STRETCH, Math.min(MAX_STRETCH, beyond * STRETCH_PER_SECOND));
    return this.#play(now, start, duration, rate);
  }

  #settle(now: number) {
    this.#since = now;
    this.#low = Infinity;
  }

  #play(now: number, at: number, duration: number, rate: number) {
    if (this.#since === 0) this.#settle(now);
    this.#next = at + duration / rate;
    return { at, rate };
  }

  // The stream stopped: the next packet starts it again.
  restart() {
    this.#next = null;
  }

  stats(now: number): PlayoutStats {
    const lead = this.#next === null ? 0 : Math.max(0, this.#next - now);
    return { leadMs: lead * 1000, targetMs: this.#target * 1000, underruns: this.#underruns, dropped: this.#dropped };
  }
}

const OPUS_CONFIG: AudioDecoderConfig = { codec: "opus", sampleRate: OPUS_RATE, numberOfChannels: OPUS_CHANNELS };

// The formats this browser plays, the one the Agent should prefer first.
export async function playableFormats(): Promise<AudioFormat[]> {
  if (typeof AudioContext === "undefined") return [];
  const formats: AudioFormat[] = [];
  if (typeof AudioDecoder !== "undefined") {
    const support = await AudioDecoder.isConfigSupported(OPUS_CONFIG).catch(() => null);
    if (support?.supported) formats.push("Opus");
  }
  formats.push("Pcm16");
  return formats;
}

export type AudioStats = PlayoutStats & { format: AudioFormat | null; packets: number; bytes: number };

// Plays the device's audio packets through `context`.
export class RemoteAudio {
  readonly #context: AudioContext;
  readonly #output: GainNode;
  readonly #playout = new Playout();
  readonly #timeline = new OpusTimeline();
  #decoder: AudioDecoder | null = null;
  // The timestamp the next decoded Opus frame should have.
  #expected: number | null = null;
  #format: AudioFormat | null = null;
  #packets = 0;
  #bytes = 0;
  #closed = false;

  constructor(context: AudioContext) {
    this.#context = context;
    this.#output = new GainNode(context);
    this.#output.connect(context.destination);
  }

  #play(buffer: AudioBuffer, gap = 0) {
    const slot = this.#playout.schedule(this.#context.currentTime, buffer.duration, gap);
    if (!slot) return;
    const source = new AudioBufferSourceNode(this.#context, { buffer, playbackRate: slot.rate });
    source.connect(this.#output);
    source.start(slot.at);
  }

  pcm(bytes: Uint8Array) {
    if (this.#closed) return;
    const packet = parsePcm(bytes);
    if (!packet) return;
    this.#count("Pcm16", bytes.length);
    let buffer: AudioBuffer;
    try {
      buffer = new AudioBuffer({ length: packet.frames, numberOfChannels: packet.channels, sampleRate: packet.rate });
    } catch {
      // A rate this browser can't play.
      return;
    }
    packet.planes.forEach((plane, channel) => buffer.copyToChannel(plane, channel));
    this.#play(buffer);
  }

  opus(bytes: Uint8Array) {
    if (this.#closed || typeof AudioDecoder === "undefined") return;
    const packet = parseOpus(bytes);
    if (!packet) return;
    const place = this.#timeline.next(packet.sequence);
    if (!place) return;
    this.#count("Opus", bytes.length);
    if (place.reset || !this.#decoder || this.#decoder.state !== "configured") this.#startDecoder();
    try {
      this.#decoder?.decode(new EncodedAudioChunk({ type: "key", timestamp: place.timestamp, data: packet.payload }));
    } catch {
      this.#startDecoder();
    }
  }

  #count(format: AudioFormat, bytes: number) {
    this.#format = format;
    this.#packets += 1;
    this.#bytes += bytes;
  }

  #startDecoder() {
    if (this.#decoder?.state !== "closed") this.#decoder?.close();
    this.#expected = null;
    const decoder = new AudioDecoder({
      output: (data) => this.#decoded(decoder, data),
      error: () => {
        if (this.#decoder === decoder) this.#decoder = null;
      },
    });
    decoder.configure(OPUS_CONFIG);
    this.#decoder = decoder;
  }

  #decoded(decoder: AudioDecoder, data: AudioData) {
    try {
      if (this.#closed || decoder !== this.#decoder || data.numberOfFrames === 0) return;
      const buffer = new AudioBuffer({ length: data.numberOfFrames, numberOfChannels: data.numberOfChannels, sampleRate: data.sampleRate });
      const plane = new Float32Array(data.numberOfFrames);
      for (let channel = 0; channel < data.numberOfChannels; channel += 1) {
        data.copyTo(plane, { planeIndex: channel, format: "f32-planar" });
        buffer.copyToChannel(plane, channel);
      }
      // Packets lost before this one leave silence of their length.
      const gap = this.#expected === null ? 0 : Math.max(0, (data.timestamp - this.#expected) / 1e6);
      this.#expected = data.timestamp + (data.numberOfFrames / data.sampleRate) * 1e6;
      this.#play(buffer, gap);
    } finally {
      data.close();
    }
  }

  stats(): AudioStats {
    return { ...this.#playout.stats(this.#context.currentTime), format: this.#format, packets: this.#packets, bytes: this.#bytes };
  }

  close() {
    this.#closed = true;
    if (this.#decoder && this.#decoder.state !== "closed") this.#decoder.close();
    this.#decoder = null;
    this.#output.disconnect();
  }
}
