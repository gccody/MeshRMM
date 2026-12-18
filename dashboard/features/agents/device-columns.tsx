import type { ReactNode } from "react";
import { fitColumns, parseColumnList } from "../../lib/columns";
import { timeFormat } from "../../lib/format";
import { formatBytes, formatPercent, percentOf } from "../metrics/model";
import { UsageBar } from "../metrics/usage-meter";
import { TagChips } from "../tags/tag-chip";
import type { DeviceSortKey } from "./device-filters";
import type { DeviceStore } from "./device-store";
import type { Agent, Tag } from "./types";
import { useDeviceReading } from "./use-devices";

// The Devices table's optional columns, beside the device's name and its
// actions, which every row has. A new column is an entry here: the table
// lays it out, offers it in its Columns menu, and drops it when the window
// is too narrow, lowest priority first.

export type DeviceColumnId = "company" | "os" | "cpu" | "memory" | "tags" | "ip" | "model" | "serial" | "agent" | "enrolled";

// What a cell shows its device with.
export type CellContext = {
  agent: Agent;
  companyName: string | null;
  tags: readonly Tag[];
  devices: DeviceStore;
};

export type DeviceColumn = {
  id: DeviceColumnId;
  label: string;
  // Its width as a grid track, and the least it needs to be shown.
  track: string;
  min: number;
  // When the table is too narrow for every chosen column, the lowest go first.
  priority: number;
  sort?: DeviceSortKey;
  // Shown until the user chooses otherwise.
  initial: boolean;
  cell: (context: CellContext) => ReactNode;
};

const enrolled = timeFormat({ year: "numeric", month: "short", day: "numeric" });

const none = <span className="cell-none">—</span>;

const text = (value: string | null | undefined, className?: string) =>
  value ? <span className={className} title={value}>{value}</span> : none;

export const DEVICE_COLUMNS: readonly DeviceColumn[] = [
  { id: "company", label: "Company", track: "minmax(120px, 1fr)", min: 120, priority: 8, sort: "company", initial: true, cell: ({ companyName }) => text(companyName) },
  { id: "os", label: "Operating system", track: "minmax(150px, 1.2fr)", min: 150, priority: 6, sort: "os", initial: true, cell: ({ agent }) => text(agent.system?.os) },
  { id: "cpu", label: "CPU", track: "96px", min: 96, priority: 7, initial: true, cell: ({ agent, devices }) => <Usage agent={agent} devices={devices} measure="cpu" /> },
  { id: "memory", label: "Memory", track: "96px", min: 96, priority: 5, initial: true, cell: ({ agent, devices }) => <Usage agent={agent} devices={devices} measure="memory" /> },
  { id: "tags", label: "Tags", track: "minmax(120px, 1fr)", min: 120, priority: 3, initial: true, cell: ({ tags }) => tags.length ? <TagChips tags={tags} limit={1} /> : none },
  { id: "ip", label: "IP address", track: "minmax(104px, 0.8fr)", min: 104, priority: 4, sort: "ip", initial: true, cell: ({ agent }) => <Addresses agent={agent} /> },
  { id: "model", label: "Model", track: "minmax(130px, 1fr)", min: 130, priority: 2, sort: "model", initial: false, cell: ({ agent }) => text([agent.system?.manufacturer, agent.system?.model].filter(Boolean).join(" ")) },
  { id: "serial", label: "Serial number", track: "minmax(110px, 0.8fr)", min: 110, priority: 1, sort: "serial", initial: false, cell: ({ agent }) => text(agent.system?.serial_number, "mono") },
  { id: "agent", label: "Agent version", track: "104px", min: 104, priority: 0, sort: "agent_version", initial: false, cell: ({ agent }) => text(agent.agent_version, "numeric") },
  { id: "enrolled", label: "Enrolled", track: "104px", min: 104, priority: 0, sort: "enrolled", initial: false, cell: ({ agent }) => agent.created_at ? <span className="numeric">{enrolled(agent.created_at)}</span> : none },
];

export const INITIAL_COLUMNS: readonly DeviceColumnId[] = DEVICE_COLUMNS.filter((column) => column.initial).map((column) => column.id);

// The columns the user chose, as stored: see parseColumnList.
export const parseColumns = (value: string | null) => parseColumnList(value, DEVICE_COLUMNS);

// The chosen columns that fit `width`, the room left after the name and the
// actions.
export const fittingColumns = (chosen: readonly DeviceColumnId[], width: number) => fitColumns(DEVICE_COLUMNS, chosen, width);

// An online device's CPU load or memory use, live while its row is drawn.
function Usage({ agent, devices, measure }: { agent: Agent; devices: DeviceStore; measure: "cpu" | "memory" }) {
  const reading = useDeviceReading(devices, agent.id);
  if (!agent.connected || !reading) return none;
  const percent = measure === "cpu" ? reading.cpu_percent : percentOf(reading.memory_used_bytes, reading.memory_total_bytes);
  const title = measure === "cpu"
    ? `CPU ${formatPercent(percent)}`
    : `Memory ${formatBytes(reading.memory_used_bytes)} of ${formatBytes(reading.memory_total_bytes)}`;
  return <span className="usage-cell" title={title}><UsageBar percent={percent} /><span>{formatPercent(percent)}</span></span>;
}

// The device's first address, with the rest and its public one on hover.
function Addresses({ agent }: { agent: Agent }) {
  const system = agent.system;
  const first = system?.ip_addresses[0] ?? system?.public_ip;
  if (!system || !first) return none;
  const all = [...system.ip_addresses, ...(system.public_ip ? [`${system.public_ip} (public)`] : [])].join("\n");
  const more = system.ip_addresses.length - 1;
  return <span className="numeric" title={all}>{first}{more > 0 && <span className="cell-more"> +{more}</span>}</span>;
}
