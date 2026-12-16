import { Activity, CircleAlert, LoaderCircle } from "lucide-react";
import { timeFormat } from "../../lib/format";
import type { Agent } from "../agents/types";
import { MetricChart, type Series } from "./metric-chart";
import {
  METRICS_RANGES,
  type MetricsPoint,
  type MetricsRange,
  type MetricsReading,
  formatBitRate,
  formatBytes,
  formatPercent,
  niceCeiling,
  storageOf,
} from "./model";
import type { useDeviceMetrics } from "./use-device-metrics";

const CPU: Series[] = [{ label: "CPU", tone: "series-1", value: (point) => point.cpu_percent, format: formatPercent }];
const MEMORY: Series[] = [{ label: "Used", tone: "series-1", value: (point) => point.memory_used_bytes, format: formatBytes }];
const NETWORK: Series[] = [
  { label: "Received", tone: "series-1", value: (point) => point.network_received_bytes_per_second, format: formatBitRate },
  { label: "Sent", tone: "series-2", value: (point) => point.network_sent_bytes_per_second, format: formatBitRate },
];
const STORAGE: Series[] = [{ label: "Used", tone: "series-1", value: (point) => point.storage_used_bytes, format: formatBytes }];
const pointTime = timeFormat({ month: "short", day: "numeric", hour: "numeric", minute: "2-digit", second: "2-digit" });

// The device's resource usage over a range, live or past, as charts and a
// table of the readings.
export function DevicePerformance({ agent, range, onRange, metrics, latest }: {
  agent: Agent;
  range: MetricsRange;
  onRange: (range: MetricsRange) => void;
  metrics: ReturnType<typeof useDeviceMetrics>;
  latest: MetricsReading | null;
}) {
  const { data, loading, error } = metrics;
  const spanMs = METRICS_RANGES.find((entry) => entry.id === range)!.spanMs;
  const points = data?.points ?? [];
  const end = Math.max(points.at(-1)?.at ?? 0, latest?.at ?? 0, data?.loadedAt ?? 0);
  const domain: [number, number] = [end - spanMs, end];
  const stepMs = data?.step_ms ?? 5_000;
  const periodMs = range === "live" ? null : stepMs;
  const memoryTotal = Math.max(latest?.memory_total_bytes ?? 0, ...points.map((point) => point.memory_total_bytes));
  const storageTotal = Math.max(storageOf(latest?.volumes ?? []).total, ...points.map((point) => point.storage_total_bytes));
  const networkPeak = Math.max(0, ...points.flatMap((point) => [point.network_received_bytes_per_second, point.network_sent_bytes_per_second]));
  const chart = { points, domain, gapMs: stepMs * 3, periodMs };

  return (
    <div className="device-performance">
      <div className="tab-toolbar">
        <div className="segmented" role="group" aria-label="Time range">
          {METRICS_RANGES.map((entry) => (
            <button key={entry.id} type="button" aria-pressed={range === entry.id} onClick={() => onRange(entry.id)}>{entry.label}</button>
          ))}
        </div>
        {loading && data && <LoaderCircle size={15} className="spin muted" aria-label="Loading" />}
      </div>
      {error && <div className="error-banner" role="alert"><CircleAlert size={16} aria-hidden="true" /><span>{error}</span></div>}
      {!data ? (
        <div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading resource usage…</strong></div>
      ) : !points.length ? (
        <div className={`empty-state compact${loading ? " refreshing" : ""}`}>
          <Activity size={22} aria-hidden="true" />
          <strong>{range === "live" ? "No live readings" : "No readings in this range"}</strong>
          <span>
            {range === "live"
              ? agent.connected ? "An online device reports every few seconds." : "The device reports while it’s online."
              : "Each online device’s usage is kept for 7 days."}
          </span>
        </div>
      ) : (
        <>
          <div className={`metric-charts${loading ? " refreshing" : ""}`}>
            <MetricChart {...chart} title="CPU" area series={CPU} yMax={100} formatTick={(value) => `${value}%`} headline={latest && formatPercent(latest.cpu_percent)} />
            <MetricChart {...chart} title="Memory" area series={MEMORY} yMax={memoryTotal || 1} formatTick={formatBytes} headline={latest && `${formatBytes(latest.memory_used_bytes)} of ${formatBytes(latest.memory_total_bytes)}`} />
            <MetricChart {...chart} title="Network" series={NETWORK} yMax={niceCeiling(Math.max(networkPeak * 8, 1_000)) / 8} formatTick={formatBitRate} headline={latest && `↓ ${formatBitRate(latest.network_received_bytes_per_second)}  ↑ ${formatBitRate(latest.network_sent_bytes_per_second)}`} />
            <MetricChart {...chart} title="Storage" area series={STORAGE} yMax={storageTotal || 1} formatTick={formatBytes} headline={latest && `${formatBytes(storageOf(latest.volumes).used)} of ${formatBytes(storageOf(latest.volumes).total)}`} />
          </div>
          <DataTable points={points} />
        </>
      )}
    </div>
  );
}

// Every point the charts show, newest first, for reading exact values
// without a pointer.
function DataTable({ points }: { points: readonly MetricsPoint[] }) {
  const rows = [...points].reverse();
  return (
    <details className="metric-table">
      <summary>Show the data as a table</summary>
      <div className="table-scroll">
        <table className="data-table">
          <thead>
            <tr><th scope="col">Time</th><th scope="col" className="numeric">CPU</th><th scope="col" className="numeric">Memory</th><th scope="col" className="numeric">Received</th><th scope="col" className="numeric">Sent</th><th scope="col" className="numeric">Storage used</th></tr>
          </thead>
          <tbody>
            {rows.map((point) => (
              <tr key={point.at}>
                <th scope="row">{pointTime(point.at)}</th>
                <td className="numeric">{formatPercent(point.cpu_percent)}</td>
                <td className="numeric">{formatBytes(point.memory_used_bytes)}</td>
                <td className="numeric">{formatBitRate(point.network_received_bytes_per_second)}</td>
                <td className="numeric">{formatBitRate(point.network_sent_bytes_per_second)}</td>
                <td className="numeric">{formatBytes(point.storage_used_bytes)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </details>
  );
}
