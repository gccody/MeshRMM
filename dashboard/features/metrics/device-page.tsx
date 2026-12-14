import { Activity, AppWindow, ArrowLeft, Building2, CircleAlert, Cog, Cpu, FolderOpen, FolderTree, Gauge, Laptop, Lock, LoaderCircle, MonitorOff, Network, Package, Radar, ShieldCheck, Tag, Terminal, Workflow } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { NO_COMPANY, DEFAULT_DEVICE_FILTERS, serializeDeviceFilters } from "../agents/device-filters";
import { companyName } from "../agents/model";
import { DeviceAlerts } from "../alerts/device-alerts";
import { MoveDeviceDialog } from "../companies/company-dialogs";
import { DeviceMonitors } from "../monitors/device-monitors";
import { DeviceNotes } from "../notes/device-notes";
import { CredentialsSection } from "../credentials/credentials-section";
import { LocalAdminSection } from "../local-admin-passwords/device-section";
import { FieldValues } from "../custom-fields/field-values";
import type { FieldOwner } from "../custom-fields/fields-api";
import { DeviceSecurity } from "../security/device-security";
import { DeviceSystem, type SystemTab } from "../system-info/device-system";
import { tagsOf } from "../tags/model";
import { TagChips } from "../tags/tag-chip";
import { TagDevicesDialog } from "../tags/tag-dialogs";
import { terminalPagePath } from "../terminal/model";
import { filesPagePath } from "../files/model";
import { TOOLS, TOOL_LABELS, type Tool, canViewTool, toolsPagePath, unavailableReason } from "../tools/model";
import { DeviceUpdates } from "../updates/device-updates";
import { DeviceApplications } from "../applications/device-applications";
import { DeviceWake } from "../wake/device-wake";
import { DeviceMaintenance } from "../maintenance/device-maintenance";
import { HeaderActions } from "../workspace/header-actions";
import { useWorkspace } from "../workspace/workspace-context";
import { timeFormat } from "../../lib/format";
import { useCompanies, useDevice, useDeviceReading, useTags } from "../agents/use-devices";
import { MetricChart, type Series } from "./metric-chart";
import {
  METRICS_RANGES,
  type MetricsPoint,
  type MetricsRange,
  type MetricsReading,
  formatBitRate,
  formatBytes,
  formatPercent,
  formatUptime,
  niceCeiling,
  percentOf,
  storageOf,
} from "./model";
import { UsageBar } from "./usage-meter";
import { useDeviceMetrics } from "./use-device-metrics";

const CPU: Series[] = [{ label: "CPU", tone: "series-1", value: (point) => point.cpu_percent, format: formatPercent }];
const MEMORY: Series[] = [{ label: "Used", tone: "series-1", value: (point) => point.memory_used_bytes, format: formatBytes }];
const NETWORK: Series[] = [
  { label: "Received", tone: "series-1", value: (point) => point.network_received_bytes_per_second, format: formatBitRate },
  { label: "Sent", tone: "series-2", value: (point) => point.network_sent_bytes_per_second, format: formatBitRate },
];
const STORAGE: Series[] = [{ label: "Used", tone: "series-1", value: (point) => point.storage_used_bytes, format: formatBytes }];
const pointTime = timeFormat({ month: "short", day: "numeric", hour: "numeric", minute: "2-digit", second: "2-digit" });

const isRange = (value: string | null): value is MetricsRange => METRICS_RANGES.some((range) => range.id === value);

type DeviceTab = "usage" | SystemTab | "security" | "updates" | "applications" | "monitors";

const TABS: { id: DeviceTab; label: string; icon: typeof Gauge }[] = [
  { id: "usage", label: "Usage", icon: Gauge },
  { id: "hardware", label: "Hardware", icon: Cpu },
  { id: "software", label: "Software", icon: Package },
  { id: "network", label: "Network", icon: Network },
  { id: "security", label: "Security", icon: Lock },
  { id: "updates", label: "Updates", icon: ShieldCheck },
  { id: "applications", label: "Applications", icon: AppWindow },
  { id: "monitors", label: "Monitors", icon: Radar },
];

const isTab = (value: string | null): value is DeviceTab => TABS.some((tab) => tab.id === value);

// `/device?id=…&tab=…`: one device's resource usage, live or over a range,
// its hardware, software and network, and its operating system updates.
export function DevicePage() {
  const { inventory, authorizedFetch, can, setPageTitle } = useWorkspace();
  const [moving, setMoving] = useState(false);
  const moveOpener = useRef<HTMLButtonElement>(null);
  const [tagging, setTagging] = useState(false);
  const tagOpener = useRef<HTMLButtonElement>(null);
  const [searchParams, setSearchParams] = useSearchParams();
  const deviceId = searchParams.get("id") ?? "";
  const requestedRange = searchParams.get("range");
  const range: MetricsRange = isRange(requestedRange) ? requestedRange : "live";
  const requestedTab = searchParams.get("tab");
  const canSeeUpdates = can("updates.view");
  const canSeeApplications = can("applications.view");
  const canSeeMonitors = can("alerts.view");
  const allowed = (id: DeviceTab) =>
    (id !== "updates" || canSeeUpdates) && (id !== "applications" || canSeeApplications) && (id !== "monitors" || canSeeMonitors);
  const tabs = TABS.filter(({ id }) => allowed(id));
  const tab: DeviceTab = isTab(requestedTab) && allowed(requestedTab) ? requestedTab : "usage";
  const agent = useDevice(inventory.devices, deviceId);
  const fieldOwner = useMemo<FieldOwner>(() => ({ kind: "device", id: deviceId }), [deviceId]);
  const live = useDeviceReading(inventory.devices, deviceId);
  const companies = useCompanies(inventory.devices);
  const tags = useTags(inventory.devices);
  const { data, loading, error } = useDeviceMetrics({ authorizedFetch, deviceId, range, latest: live });

  useEffect(() => {
    setPageTitle(agent?.name ?? null);
    return () => setPageTitle(null);
  }, [agent?.name, setPageTitle]);

  const chooseRange = (next: MetricsRange) => {
    const params = new URLSearchParams({ id: deviceId });
    if (next !== "live") params.set("range", next);
    setSearchParams(params, { replace: true });
  };
  const tabPath = (next: DeviceTab) => {
    const params = new URLSearchParams({ id: deviceId });
    if (next !== "usage") params.set("tab", next);
    return `?${params}`;
  };

  if (inventory.hasData && !agent) {
    return (
      <div className="empty-state">
        <MonitorOff size={22} aria-hidden="true" />
        <strong>Device not found</strong>
        <span>It may have been deleted.</span>
        <Link className="secondary-button" to="/">Back to devices</Link>
      </div>
    );
  }

  const latest = agent?.connected ? live ?? data?.latest ?? null : null;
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
    <>
      {tab === "usage" && <HeaderActions>
        <div className="segmented" role="group" aria-label="Time range">
          {METRICS_RANGES.map((entry) => (
            <button key={entry.id} type="button" aria-pressed={range === entry.id} onClick={() => chooseRange(entry.id)}>{entry.label}</button>
          ))}
        </div>
      </HeaderActions>}

      <div className="device-page">
        <div className="device-status">
          <Link to="/" className="back-link"><ArrowLeft size={15} aria-hidden="true" />Devices</Link>
          {agent && <StatusLine connected={agent.connected} updatingTo={agent.updating_to} latest={latest} />}
          {agent?.system && (
            <p className="status-line">
              <Laptop size={15} aria-hidden="true" />
              <span>{[agent.system.os, agent.system.model].filter(Boolean).join(" · ")}</span>
            </p>
          )}
          {agent && (
            <p className="status-line">
              <Building2 size={15} aria-hidden="true" />
              <Link to={`/${serializeDeviceFilters({ ...DEFAULT_DEVICE_FILTERS, company: agent.company_id || NO_COMPANY })}`} className="back-link">
                {companyName(companies, agent.company_id) ?? "No company"}
              </Link>
              {can("companies.manage") && <button ref={moveOpener} type="button" className="link-button" onClick={() => setMoving(true)} aria-haspopup="dialog">Move</button>}
            </p>
          )}
          {agent && (
            <p className="status-line device-page-tags">
              <Tag size={15} aria-hidden="true" />
              {agent.tag_ids?.length ? <TagChips tags={tagsOf(agent.tag_ids, tags)} /> : <span>No tags</span>}
              {can("devices.edit") && <button ref={tagOpener} type="button" className="link-button" onClick={() => setTagging(true)} aria-haspopup="dialog">Edit tags</button>}
            </p>
          )}
          {agent?.connected && (can("terminal.connect") || can("terminal.connect_system") || can("files.browse") || TOOLS.some((tool) => canViewTool(can, tool))) && (
            <span className="device-links">
              {(can("terminal.connect") || can("terminal.connect_system")) && (
                <a className="secondary-button device-terminal" href={terminalPagePath(agent.id)} target="_blank" rel="noreferrer" aria-label={`Open a terminal on ${agent.name} in a new tab`}>
                  <Terminal size={15} aria-hidden="true" />Terminal
                </a>
              )}
              {can("files.browse") && (
                <a className="secondary-button device-terminal" href={filesPagePath(agent.id)} target="_blank" rel="noreferrer" aria-label={`Browse the files on ${agent.name} in a new tab`}>
                  <FolderOpen size={15} aria-hidden="true" />Files
                </a>
              )}
              {TOOLS.filter((tool) => canViewTool(can, tool)).map((tool) => {
                const Icon = TOOL_ICONS[tool];
                const reason = unavailableReason(tool, agent.platform);
                return reason ? (
                  <span key={tool} className="secondary-button device-terminal" aria-disabled="true" title={reason}>
                    <Icon size={15} aria-hidden="true" />{TOOL_LABELS[tool]}
                  </span>
                ) : (
                  <a key={tool} className="secondary-button device-terminal" href={toolsPagePath(agent.id, tool)} target="_blank" rel="noreferrer" aria-label={`Open ${TOOL_LABELS[tool].toLowerCase()} on ${agent.name} in a new tab`}>
                    <Icon size={15} aria-hidden="true" />{TOOL_LABELS[tool]}
                  </a>
                );
              })}
            </span>
          )}
        </div>
        {agent && <DeviceMaintenance key={agent.id} agent={agent} />}
        {agent && <DeviceWake key={agent.id} agent={agent} />}
        {agent && <DeviceNotes key={agent.id} agent={agent} />}
        {agent && <FieldValues key={agent.id} owner={fieldOwner} canEdit={can("devices.edit")} />}
        {agent && <CredentialsSection key={`credentials-${agent.id}`} owner={fieldOwner} companyName={companyName(companies, agent.company_id)} />}
        {agent && <LocalAdminSection key={`local-admin-${agent.id}`} deviceId={agent.id} />}

        <nav className="toolbox-tabs area-tabs device-tabs" aria-label="Device">
          {tabs.map(({ id, label, icon: Icon }) => (
            <Link key={id} to={tabPath(id)} replace aria-current={tab === id ? "page" : undefined}>
              <Icon size={16} aria-hidden="true" />{label}
            </Link>
          ))}
        </nav>

        {tab === "monitors" ? agent && <DeviceMonitors key={agent.id} agent={agent} />
        : tab === "security" ? agent && <DeviceSecurity key={agent.id} agent={agent} />
        : tab === "updates" ? agent && <DeviceUpdates key={agent.id} agent={agent} />
        : tab === "applications" ? agent && <DeviceApplications key={agent.id} agent={agent} />
        : tab !== "usage" ? agent && <DeviceSystem key={agent.id} agent={agent} tab={tab} /> : <>
        {error && <div className="error-banner" role="alert"><CircleAlert size={16} aria-hidden="true" /><span>{error}</span></div>}

        {(latest || agent?.connected) && <Summary latest={latest} />}

        {agent && can("alerts.view") && <DeviceAlerts deviceId={agent.id} />}

        {!data ? (
          <div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading resource usage…</strong></div>
        ) : !points.length ? (
          <div className={`empty-state compact${loading ? " refreshing" : ""}`}>
            <Activity size={22} aria-hidden="true" />
            <strong>{range === "live" ? "No live readings" : "No readings in this range"}</strong>
            <span>
              {range === "live"
                ? agent?.connected ? "An online device reports every few seconds." : "The device reports while it’s online."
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

        {latest && latest.volumes.length > 0 && <Volumes reading={latest} />}
        </>}
      </div>
      {moving && agent && <MoveDeviceDialog agent={agent} returnFocus={moveOpener} onClose={() => setMoving(false)} />}
      {tagging && agent && <TagDevicesDialog agents={[agent]} returnFocus={tagOpener} onClose={() => setTagging(false)} />}
    </>
  );
}

// The remote tools' icons, for their links beside the terminal and files.
const TOOL_ICONS: Record<Tool, typeof Cog> = { processes: Workflow, services: Cog, registry: FolderTree };

function StatusLine({ connected, updatingTo, latest }: { connected: boolean; updatingTo?: string; latest: MetricsReading | null }) {
  const tone = connected ? "online" : updatingTo ? "updating" : "offline";
  return (
    <p className="status-line">
      <i className={`led ${tone}`} aria-hidden="true" />
      <span>{connected ? "Online" : updatingTo ? `Updating to ${updatingTo}` : "Offline"}</span>
      {latest && <><span aria-hidden="true">·</span><span>Up {formatUptime(latest.uptime_seconds)}</span></>}
    </p>
  );
}

// The latest reading at a glance; an online device that hasn't reported yet
// shows that it's waiting.
function Summary({ latest }: { latest: MetricsReading | null }) {
  const storage = storageOf(latest?.volumes ?? []);
  const memory = latest ? percentOf(latest.memory_used_bytes, latest.memory_total_bytes) : 0;
  const disk = percentOf(storage.used, storage.total);
  const empty = "Waiting…";
  return (
    <dl className="metric-summary">
      <div>
        <dt>CPU</dt>
        <dd>{latest ? formatPercent(latest.cpu_percent) : empty}</dd>
        {latest && <UsageBar percent={latest.cpu_percent} />}
      </div>
      <div>
        <dt>Memory</dt>
        <dd>{latest ? formatPercent(memory) : empty}</dd>
        {latest && <><UsageBar percent={memory} /><small>{formatBytes(latest.memory_used_bytes)} of {formatBytes(latest.memory_total_bytes)}</small></>}
      </div>
      <div>
        <dt>Network</dt>
        <dd>{latest ? formatBitRate(latest.network_received_bytes_per_second + latest.network_sent_bytes_per_second) : empty}</dd>
        {latest && <small>↓ {formatBitRate(latest.network_received_bytes_per_second)} · ↑ {formatBitRate(latest.network_sent_bytes_per_second)}</small>}
      </div>
      <div>
        <dt>Storage</dt>
        <dd>{latest && storage.total ? formatPercent(disk) : empty}</dd>
        {latest && storage.total > 0 && <><UsageBar percent={disk} /><small>{formatBytes(storage.total - storage.used)} free of {formatBytes(storage.total)}</small></>}
      </div>
    </dl>
  );
}

function Volumes({ reading }: { reading: MetricsReading }) {
  return (
    <section className="volume-list" aria-label="Volumes">
      <h3>Volumes</h3>
      <ul>
        {reading.volumes.map((volume) => {
          const used = volume.total_bytes - volume.free_bytes;
          const percent = percentOf(used, volume.total_bytes);
          return (
            <li key={volume.name}>
              <strong title={volume.name}>{volume.name}</strong>
              <UsageBar percent={percent} />
              <span>{formatPercent(percent)}</span>
              <small>{formatBytes(volume.free_bytes)} free of {formatBytes(volume.total_bytes)}</small>
            </li>
          );
        })}
      </ul>
    </section>
  );
}

// Every point the charts show, for reading exact values without a pointer.
function DataTable({ points }: { points: MetricsPoint[] }) {
  if (!points.length) return null;
  return (
    <details className="metric-table">
      <summary>Show the data as a table</summary>
      <div className="table-scroll">
        <table className="data-table">
          <thead>
            <tr><th scope="col">Time</th><th scope="col">CPU</th><th scope="col">Memory</th><th scope="col">Received</th><th scope="col">Sent</th><th scope="col">Storage used</th></tr>
          </thead>
          <tbody>
            {[...points].reverse().map((point) => (
              <tr key={point.at}>
                <th scope="row">{pointTime(point.at)}</th>
                <td>{formatPercent(point.cpu_percent)}</td>
                <td>{formatBytes(point.memory_used_bytes)}</td>
                <td>{formatBitRate(point.network_received_bytes_per_second)}</td>
                <td>{formatBitRate(point.network_sent_bytes_per_second)}</td>
                <td>{formatBytes(point.storage_used_bytes)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </details>
  );
}
