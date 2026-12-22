// Where a frame's delay comes from, for the diagnostics overlay: how long
// each drawn frame spent in each stage, and an estimate of how far apart
// the two computers' clocks are, which the stages that start on the device
// and end here need. A port of the native viewer's remote/src/latency.rs.
// Times are microseconds, on the clock of the computer they were taken on.
import type { ClockSync } from "./protocol.ts";
import type { EncodedFrame } from "./video.ts";

// How far back the statistics look, from the newest frame: a still screen
// keeps showing those of the last frames that came.
const WINDOW_US = 10_000_000;
// The most frames kept, for a stream far faster than any the device sends.
const MAX_SAMPLES = 2_000;
// How far two computers' clocks may drift apart in a second: quartz stays
// within 100 between a pair, and time synchronisation adds to it while it
// adjusts a clock's rate.
const MAX_DRIFT_PER_SECOND_US = 200;

export type ClockReply = Extract<ClockSync, { Reply: unknown }>["Reply"];

// How far the device's clock is ahead of this one: somewhere between two
// bounds, which were last right at `atUs`.
type Bounds = { low: number; high: number; atUs: number };

function aged(bounds: Bounds, nowUs: number): Bounds {
  const drift = (Math.max(0, nowUs - bounds.atUs) / 1_000_000) * MAX_DRIFT_PER_SECOND_US;
  return { low: bounds.low - drift, high: bounds.high + drift, atUs: nowUs };
}

// The clock difference every exchange so far allows. An exchange that a
// queue held up proves little and changes little; the ones with the least
// delay in either direction set the bounds.
export class ClockOffset {
  #bounds: Bounds | null = null;

  // Takes the device's answer to a probe, and returns their round trip, or
  // null for an answer that can't be.
  observe(reply: ClockReply, nowUs: number): number | null {
    // The probe can't have arrived before it was sent, nor the answer.
    const exchange: Bounds = { low: reply.sent_us - nowUs, high: reply.received_us - reply.probe_sent_us, atUs: nowUs };
    if (exchange.low > exchange.high || reply.sent_us < reply.received_us) return null;
    const bounds = this.#bounds && aged(this.#bounds, nowUs);
    const agreed = bounds && { low: Math.max(bounds.low, exchange.low), high: Math.min(bounds.high, exchange.high), atUs: nowUs };
    // No difference fits both when a clock jumped, as when a computer
    // slept: start again from this exchange.
    this.#bounds = agreed && agreed.low <= agreed.high ? agreed : exchange;
    return exchange.high - exchange.low;
  }

  // The device's clock less this one, and how wrong that may be.
  estimate(nowUs: number): { offsetUs: number; errorUs: number } | null {
    if (!this.#bounds) return null;
    const { low, high } = aged(this.#bounds, nowUs);
    return { offsetUs: (low + high) / 2, errorUs: (high - low) / 2 };
  }
}

// A stage's median and 95th percentile, in milliseconds.
export type Summary = { typicalMs: number; highMs: number };

export function summarize(samples: number[]): Summary | null {
  if (samples.length === 0) return null;
  const sorted = [...samples].sort((a, b) => a - b);
  // The nearest rank: the smallest sample that covers the share.
  const percentile = (percent: number) => sorted[Math.ceil((sorted.length * percent) / 100) - 1] / 1_000;
  return { typicalMs: percentile(50), highMs: percentile(95) };
}

class Recent<T> {
  readonly #samples: { atUs: number; value: T }[] = [];

  push(atUs: number, value: T) {
    let stale = Math.max(0, this.#samples.length - MAX_SAMPLES + 1);
    while (stale < this.#samples.length && atUs - this.#samples[stale].atUs > WINDOW_US) stale += 1;
    this.#samples.splice(0, stale);
    this.#samples.push({ atUs, value });
  }

  summary(stage: (value: T) => number | null): Summary | null {
    return summarize(this.#samples.map(({ value }) => stage(value)).filter((us) => us !== null));
  }
}

// When a drawn frame passed each stage: `frame` carries the device's times.
export type FrameTiming = {
  frame: Pick<EncodedFrame, "captureUs" | "encodedUs" | "sentUs">;
  // When the frame, just complete, was handed to the browser's decoder.
  receivedUs: number;
  decodedUs: number;
  drawnUs: number;
};

// One drawn frame's stages. Null is not known.
type FrameLatency = { encode: number; sendQueue: number; network: number | null; decode: number; draw: number; total: number | null };

export type LatencyReport = {
  [Stage in keyof FrameLatency | "roundTrip"]: Summary | null;
} & { clockErrorMs: number | null };

export class Latency {
  readonly #clock = new ClockOffset();
  readonly #roundTrips = new Recent<number>();
  readonly #frames = new Recent<FrameLatency>();

  clockReply(reply: ClockReply, nowUs: number) {
    const roundTrip = this.#clock.observe(reply, nowUs);
    if (roundTrip !== null) this.#roundTrips.push(nowUs, roundTrip);
  }

  frameDrawn({ frame, receivedUs, decodedUs, drawnUs }: FrameTiming) {
    const clock = this.#clock.estimate(drawnUs);
    // From the device's clock to this one. The estimate can put a frame's
    // arrival a little before it was sent; that is no time.
    const sinceDevice = (deviceUs: number, us: number) => (clock ? Math.max(0, us + clock.offsetUs - deviceUs) : null);
    this.#frames.push(drawnUs, {
      encode: Math.max(0, frame.encodedUs - frame.captureUs),
      sendQueue: Math.max(0, frame.sentUs - frame.encodedUs),
      network: sinceDevice(frame.sentUs, receivedUs),
      decode: decodedUs - receivedUs,
      draw: drawnUs - decodedUs,
      total: sinceDevice(frame.captureUs, drawnUs),
    });
  }

  report(nowUs: number): LatencyReport {
    const clock = this.#clock.estimate(nowUs);
    return {
      encode: this.#frames.summary((frame) => frame.encode),
      sendQueue: this.#frames.summary((frame) => frame.sendQueue),
      network: this.#frames.summary((frame) => frame.network),
      roundTrip: this.#roundTrips.summary((us) => us),
      decode: this.#frames.summary((frame) => frame.decode),
      draw: this.#frames.summary((frame) => frame.draw),
      total: this.#frames.summary((frame) => frame.total),
      clockErrorMs: clock && clock.errorUs / 1_000,
    };
  }
}

const shown = (summary: Summary | null) => (summary ? `${summary.typicalMs.toFixed(1)} / ${summary.highMs.toFixed(1)}` : "--");

// The overlay's lines. The browser decodes from a queue of its own, and
// doesn't say when what is drawn on a canvas reaches the screen.
export function latencyLines(report: LatencyReport): string[] {
  const estimate = report.clockErrorMs === null ? "waiting to compare the clocks" : `estimated, within ${report.clockErrorMs.toFixed(1)}`;
  return [
    "Latency in ms, typical / 95th percentile:",
    `  Device: capture and encode ${shown(report.encode)}, send queue ${shown(report.sendQueue)}`,
    `  Network: one way ${shown(report.network)} (estimated), round trip ${shown(report.roundTrip)}`,
    `  Browser: decode with its queue ${shown(report.decode)}, draw ${shown(report.draw)}`,
    `  Capture to drawn: ${shown(report.total)} (${estimate})`,
    "  Not measured: queue wait apart from decode, and present; browsers don’t report them",
  ];
}
