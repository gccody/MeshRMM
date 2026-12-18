import { Check, Copy } from "lucide-react";
import { useMemo, useState } from "react";
import { formatDateTime } from "../../lib/format";
import type { Agent } from "../agents/types";
import { DeviceAlerts } from "../alerts/device-alerts";
import { CredentialsSection } from "../credentials/credentials-section";
import { FieldValues } from "../custom-fields/field-values";
import type { FieldOwner } from "../custom-fields/fields-api";
import { LocalAdminSection } from "../local-admin-passwords/device-section";
import { DeviceNotes } from "../notes/device-notes";
import { DeviceWake } from "../wake/device-wake";
import { useWorkspace } from "../workspace/workspace-context";
import { type MetricsReading, formatBitRate, formatBytes, formatPercent, percentOf, storageOf } from "./model";
import { UsageBar } from "./usage-meter";

// A device at a glance: its usage now, its open alerts and volumes, and
// beside them what's known and kept about it.
export function DeviceOverview({ agent, latest, companyName }: { agent: Agent; latest: MetricsReading | null; companyName: string | null }) {
  const { can } = useWorkspace();
  const fieldOwner = useMemo<FieldOwner>(() => ({ kind: "device", id: agent.id }), [agent.id]);
  return (
    <div className="device-overview">
      <div className="device-main card-stack">
        {(latest || agent.connected) && <Summary latest={latest} />}
        {can("alerts.view") && <DeviceAlerts deviceId={agent.id} />}
        {latest && latest.volumes.length > 0 && <Volumes reading={latest} />}
        <DeviceWake agent={agent} />
        <DeviceNotes agent={agent} />
      </div>
      <aside className="device-side card-stack" aria-label="About this device">
        <Details agent={agent} companyName={companyName} />
        <FieldValues owner={fieldOwner} canEdit={can("devices.edit")} />
        <CredentialsSection owner={fieldOwner} companyName={companyName} />
        <LocalAdminSection deviceId={agent.id} />
      </aside>
    </div>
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
    <section className="device-section volume-list" aria-labelledby="device-volumes">
      <div className="section-heading"><h2 id="device-volumes">Volumes</h2></div>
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

// What the device reported about itself, and its ID to copy.
function Details({ agent, companyName }: { agent: Agent; companyName: string | null }) {
  const system = agent.system;
  const model = [system?.manufacturer, system?.model].filter(Boolean).join(" ");
  const rows: [string, string | null | undefined][] = [
    ["Operating system", system?.os],
    ["Model", model],
    ["Serial number", system?.serial_number],
    ["IP addresses", system?.ip_addresses.join(", ")],
    ["Public IP", system?.public_ip],
    ["Company", companyName ?? "None"],
    ["Agent version", agent.agent_version],
    ["Enrolled", agent.created_at ? formatDateTime(agent.created_at) : null],
    ["Last report", system ? formatDateTime(system.received_at) : null],
  ];
  return (
    <section className="device-section" aria-labelledby="device-details">
      <div className="section-heading"><h2 id="device-details">Details</h2></div>
      <dl className="detail-list">
        {rows.filter(([, value]) => value).map(([label, value]) => (
          <div key={label} className="detail-row"><dt>{label}</dt><dd>{value}</dd></div>
        ))}
        <div className="detail-row"><dt>Device ID</dt><dd><CopyText text={agent.id} /></dd></div>
      </dl>
    </section>
  );
}

function CopyText({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  const copy = () => {
    void navigator.clipboard?.writeText(text).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  };
  return (
    <span className="detail-value">
      <code className="mono">{text}</code>
      <button type="button" className="link-button" onClick={copy} aria-label="Copy the device ID">{copied ? <Check size={13} aria-hidden="true" /> : <Copy size={13} aria-hidden="true" />}{copied ? "Copied" : "Copy"}</button>
    </span>
  );
}
