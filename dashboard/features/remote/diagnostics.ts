// What the diagnostics overlay shows about the connection and the video,
// as the native viewer's does (remote/src/debug.rs): the route WebRTC
// chose, its round trip and bitrate, and what became of the frames.

import { latencyLines, type LatencyReport } from "./latency.ts";

type Report = Record<string, unknown>;

export type Candidate = { type: string; protocol: string; address: string; relayProtocol: string | null };

export type NetworkStats = {
  state: string;
  local: Candidate | null;
  remote: Candidate | null;
  rttMs: number | null;
  availableBps: number | null;
  // Bytes and packets received on the connection.
  bytes: number;
  packets: number;
};

const text = (value: unknown) => (typeof value === "string" ? value : "");
const number = (value: unknown) => (typeof value === "number" && Number.isFinite(value) ? value : null);

function candidate(report: Report | undefined): Candidate | null {
  if (!report) return null;
  const address = text(report.address) || text(report.ip);
  const port = number(report.port);
  return {
    type: text(report.candidateType),
    protocol: text(report.protocol),
    address: address ? `${address.includes(":") ? `[${address}]` : address}${port === null ? "" : `:${port}`}` : "",
    relayProtocol: text(report.relayProtocol) || null,
  };
}

// The selected candidate pair and its transport, from WebRTC statistics.
export function networkStats(stats: Iterable<Report>, state: string): NetworkStats {
  const reports = [...stats];
  const byId = new Map(reports.map((report) => [report.id, report]));
  const transport = reports.find((report) => report.type === "transport");
  const pair = transport && typeof transport.selectedCandidatePairId === "string"
    ? byId.get(transport.selectedCandidatePairId)
    : reports.find((report) => report.type === "candidate-pair" && (report.selected === true || (report.nominated === true && report.state === "succeeded")));
  const rtt = number(pair?.currentRoundTripTime);
  return {
    state,
    local: candidate(pair ? byId.get(pair.localCandidateId) : undefined),
    remote: candidate(pair ? byId.get(pair.remoteCandidateId) : undefined),
    rttMs: rtt === null ? null : rtt * 1000,
    availableBps: number(pair?.availableIncomingBitrate),
    bytes: number(transport?.bytesReceived) ?? number(pair?.bytesReceived) ?? 0,
    packets: number(transport?.packetsReceived) ?? number(pair?.packetsReceived) ?? 0,
  };
}

// How a candidate reaches the device: `relay (TURN over TLS)`, `host/udp`.
export function candidateLabel(candidate: Candidate | null): string {
  if (!candidate) return "--";
  const how = candidate.type === "relay" && candidate.relayProtocol
    ? `relay via ${candidate.relayProtocol === "tls" ? "TURN over TLS" : `TURN/${candidate.relayProtocol}`}`
    : `${candidate.type}/${candidate.protocol}`;
  return candidate.address ? `${how} ${candidate.address}` : how;
}

// Counts per second, over the time between two readings.
export class Rate {
  #last: { at: number; count: number } | null = null;
  #rate: number | null = null;

  update(at: number, count: number): number | null {
    if (this.#last && at > this.#last.at && count >= this.#last.count) {
      this.#rate = ((count - this.#last.count) * 1000) / (at - this.#last.at);
    }
    this.#last = { at, count };
    return this.#rate;
  }

  get value() {
    return this.#rate;
  }
}

export function formatBytes(bytes: number): string {
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(2)} MiB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} B`;
}

export function formatDuration(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  const two = (value: number) => String(value).padStart(2, "0");
  return `${two(Math.floor(seconds / 3600))}:${two(Math.floor(seconds / 60) % 60)}:${two(seconds % 60)}`;
}

const mbps = (bps: number | null) => (bps === null ? "--" : `${(bps / 1_000_000).toFixed(2)} Mbps`);
const fixed = (value: number | null, digits = 1) => (value === null ? "--" : value.toFixed(digits));

export type DiagnosticsInput = {
  sessionId: string;
  uptimeMs: number;
  network: NetworkStats | null;
  receiveBps: number | null;
  channels: string;
  display: string;
  stream: string;
  codec: string;
  fps: { receive: number | null; decode: number | null; draw: number | null };
  frames: { received: number; drawn: number };
  drops: { incomplete: number; stale: number; skipped: number; restarts: number };
  packets: { duplicate: number; invalid: number };
  latency: LatencyReport;
  audio: string;
};

// The overlay's lines.
export function diagnosticsLines(input: DiagnosticsInput): string[] {
  const network = input.network;
  return [
    `Session: ${input.sessionId}  Uptime: ${formatDuration(input.uptimeMs)}`,
    `State: ${network?.state ?? "--"}`,
    `Local: ${candidateLabel(network?.local ?? null)}`,
    `Remote: ${candidateLabel(network?.remote ?? null)}`,
    `Channels: ${input.channels}`,
    `ICE RTT: ${network?.rttMs == null ? "--" : `${network.rttMs.toFixed(1)} ms`}  Bandwidth: receive=${mbps(input.receiveBps)} available=${mbps(network?.availableBps ?? null)}`,
    `Network received: ${network?.packets ?? 0} packets / ${formatBytes(network?.bytes ?? 0)}`,
    `Display: ${input.display}  Stream: ${input.stream}`,
    `Codec: ${input.codec}`,
    `FPS: receive=${fixed(input.fps.receive)} decode=${fixed(input.fps.decode)} present=${fixed(input.fps.draw)}`,
    `Frames: received=${input.frames.received} presented=${input.frames.drawn}`,
    `Drops: network=${input.drops.incomplete} stale=${input.drops.stale} decoder restarts=${input.drops.restarts} skipped draws=${input.drops.skipped}`,
    `Packet errors: duplicate=${input.packets.duplicate} invalid=${input.packets.invalid}`,
    ...latencyLines(input.latency),
    `Audio: ${input.audio}`,
  ];
}
