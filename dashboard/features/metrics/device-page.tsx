import {
  AppWindow,
  Building2,
  ChevronDown,
  Cog,
  Copy,
  Cpu,
  Ellipsis,
  FolderOpen,
  FolderTree,
  Gauge,
  LayoutDashboard,
  Layers,
  LoaderCircle,
  Lock,
  Monitor,
  MonitorOff,
  Network,
  Package,
  Power,
  Radar,
  ShieldCheck,
  Square,
  SquareTerminal,
  Tag as TagIcon,
  Terminal,
  Trash2,
  Workflow,
  Wrench,
} from "lucide-react";
import { type ComponentType, Fragment, type ReactNode, useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { usePopover } from "../../lib/use-popover";
import { DEFAULT_DEVICE_FILTERS, NO_COMPANY, serializeDeviceFilters } from "../agents/device-filters";
import { companyName } from "../agents/model";
import { type Agent, hasBackgroundDesktop } from "../agents/types";
import { useCompanies, useDevice, useDeviceReading, useTags } from "../agents/use-devices";
import { DeviceApplications } from "../applications/device-applications";
import { MoveDeviceDialog } from "../companies/company-dialogs";
import { filesPagePath } from "../files/model";
import { DeviceMaintenance } from "../maintenance/device-maintenance";
import { StartMaintenanceDialog } from "../maintenance/maintenance-dialog";
import { DeviceMonitors } from "../monitors/device-monitors";
import { DeviceSecurity } from "../security/device-security";
import { RemoteNotices, useConnectFlow } from "../session/connect-flow";
import { DeviceSystem, type SystemTab } from "../system-info/device-system";
import { tagsOf } from "../tags/model";
import { TagChips } from "../tags/tag-chip";
import { TagDevicesDialog } from "../tags/tag-dialogs";
import { terminalPagePath } from "../terminal/model";
import { RunScriptModal } from "../toolbox/run-script-modal";
import { TOOLS, TOOL_LABELS, type Tool, canViewTool, toolsPagePath, unavailableReason } from "../tools/model";
import { DeviceUpdates } from "../updates/device-updates";
import { WakeDialog } from "../wake/wake-dialog";
import { HeaderActions } from "../workspace/header-actions";
import { useWorkspace } from "../workspace/workspace-context";
import { DeviceOverview } from "./device-overview";
import { DevicePerformance } from "./device-performance";
import { METRICS_RANGES, type MetricsRange, type MetricsReading, formatUptime } from "./model";
import { useDeviceMetrics } from "./use-device-metrics";
import "./metrics.css";

const isRange = (value: string | null): value is MetricsRange => METRICS_RANGES.some((range) => range.id === value);

type DeviceTab = "overview" | "performance" | SystemTab | "security" | "updates" | "applications" | "monitors";

type Can = ReturnType<typeof useWorkspace>["can"];

// The device page's tabs, in order. A tab is an entry here: who may see it
// and what it shows. Overview, the first, is the page without a ?tab=.
const TABS: { id: DeviceTab; label: string; icon: ComponentType<{ size?: number; "aria-hidden"?: boolean | "true" }>; allowed?: (can: Can) => boolean }[] = [
  { id: "overview", label: "Overview", icon: LayoutDashboard },
  { id: "performance", label: "Performance", icon: Gauge },
  { id: "hardware", label: "Hardware", icon: Cpu },
  { id: "software", label: "Software", icon: Package },
  { id: "network", label: "Network", icon: Network },
  { id: "security", label: "Security", icon: Lock },
  { id: "updates", label: "Updates", icon: ShieldCheck, allowed: (can) => can("updates.view") },
  { id: "applications", label: "Applications", icon: AppWindow, allowed: (can) => can("applications.view") },
  { id: "monitors", label: "Monitors", icon: Radar, allowed: (can) => can("alerts.view") },
];

// The remote tools' icons, for their menu beside the terminal and files.
const TOOL_ICONS: Record<Tool, typeof Cog> = { processes: Workflow, services: Cog, registry: FolderTree };

// `/device?id=…&tab=…`: one device, with what to do with it beside its
// name, a line of what it is, and its tabs: an overview, its resource usage,
// what it reported, its security, updates, applications and monitors.
export function DevicePage() {
  const { inventory, authorizedFetch, can, setPageTitle } = useWorkspace();
  const [searchParams, setSearchParams] = useSearchParams();
  const deviceId = searchParams.get("id") ?? "";
  const requestedRange = searchParams.get("range");
  const range: MetricsRange = isRange(requestedRange) ? requestedRange : "live";
  const requestedTab = searchParams.get("tab");
  const tabs = TABS.filter((entry) => !entry.allowed || entry.allowed(can));
  const tab: DeviceTab = tabs.find((entry) => entry.id === requestedTab)?.id ?? "overview";
  const agent = useDevice(inventory.devices, deviceId);
  const live = useDeviceReading(inventory.devices, deviceId);
  const companies = useCompanies(inventory.devices);
  const tags = useTags(inventory.devices);
  const metrics = useDeviceMetrics({ authorizedFetch, deviceId, range, latest: live });

  useEffect(() => {
    setPageTitle(agent?.name ?? null);
    return () => setPageTitle(null);
  }, [agent?.name, setPageTitle]);

  const chooseRange = (next: MetricsRange) => {
    const params = new URLSearchParams({ id: deviceId, tab: "performance" });
    if (next !== "live") params.set("range", next);
    setSearchParams(params, { replace: true });
  };
  const tabPath = (next: DeviceTab) => {
    const params = new URLSearchParams({ id: deviceId });
    if (next !== "overview") params.set("tab", next);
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
  if (!agent) return <p className="page-status" role="status"><LoaderCircle size={16} className="spin" /> Loading…</p>;

  const latest = agent.connected ? live ?? metrics.data?.latest ?? null : null;
  const company = companyName(companies, agent.company_id);
  let content: ReactNode;
  switch (tab) {
    case "overview": content = <DeviceOverview agent={agent} latest={latest} companyName={company} />; break;
    case "performance": content = <DevicePerformance agent={agent} range={range} onRange={chooseRange} metrics={metrics} latest={latest} />; break;
    case "security": content = <DeviceSecurity agent={agent} />; break;
    case "updates": content = <DeviceUpdates agent={agent} />; break;
    case "applications": content = <DeviceApplications agent={agent} />; break;
    case "monitors": content = <DeviceMonitors agent={agent} />; break;
    default: content = <DeviceSystem agent={agent} tab={tab} />;
  }

  // Keyed by the device, so moving to another starts every part afresh.
  return (
    <Fragment key={agent.id}>
      <DeviceActionsBar agent={agent} />
      <RemoteNotices />
      <div className="device-page">
        <DeviceFacts agent={agent} latest={latest} company={company} tags={tagsOf(agent.tag_ids, tags)} />
        <DeviceMaintenance agent={agent} />
        <nav className="tabs device-tabs" aria-label="Device">
          {tabs.map(({ id, label, icon: Icon }) => (
            <Link key={id} to={tabPath(id)} replace aria-current={tab === id ? "page" : undefined}>
              <Icon size={15} aria-hidden="true" />{label}
            </Link>
          ))}
        </nav>
        {content}
      </div>
    </Fragment>
  );
}

// What the device is, in a line under its name: its state, how long it's
// been up, its system, company and tags, with ways to change the last two.
function DeviceFacts({ agent, latest, company, tags }: { agent: Agent; latest: MetricsReading | null; company: string | null; tags: ReturnType<typeof tagsOf> }) {
  const { can } = useWorkspace();
  const [dialog, setDialog] = useState<"move" | "tags" | null>(null);
  const moveOpener = useRef<HTMLButtonElement>(null);
  const tagOpener = useRef<HTMLButtonElement>(null);
  const tone = agent.connected ? "online" : agent.updating_to ? "updating" : "offline";
  const system = [agent.system?.os, [agent.system?.manufacturer, agent.system?.model].filter(Boolean).join(" ")].filter(Boolean).join(" · ");
  const address = agent.system?.ip_addresses[0];
  return (
    <div className="device-facts">
      <span className={`device-state ${tone}`}>
        <i className={`led ${tone}`} aria-hidden="true" />
        {agent.connected ? "Online" : agent.updating_to ? `Updating to ${agent.updating_to}` : "Offline"}
        {latest && <span className="muted"> · up {formatUptime(latest.uptime_seconds)}</span>}
      </span>
      {system && <span className="device-fact" title={system}>{system}</span>}
      {address && <span className="device-fact numeric" title={agent.system?.ip_addresses.join(", ")}>{address}</span>}
      <span className="device-fact">
        <Building2 size={14} aria-hidden="true" />
        <Link to={`/${serializeDeviceFilters({ ...DEFAULT_DEVICE_FILTERS, company: agent.company_id || NO_COMPANY })}`} title="Show the company’s devices">{company ?? "No company"}</Link>
        {can("companies.manage") && <button ref={moveOpener} type="button" className="link-button" onClick={() => setDialog("move")} aria-haspopup="dialog">Move</button>}
      </span>
      <span className="device-fact device-fact-tags">
        <TagIcon size={14} aria-hidden="true" />
        {tags.length ? <TagChips tags={tags} limit={4} /> : <span className="muted">No tags</span>}
        {can("devices.edit") && <button ref={tagOpener} type="button" className="link-button" onClick={() => setDialog("tags")} aria-haspopup="dialog">Edit</button>}
      </span>
      {dialog === "move" && <MoveDeviceDialog agent={agent} returnFocus={moveOpener} onClose={() => setDialog(null)} />}
      {dialog === "tags" && <TagDevicesDialog agents={[agent]} returnFocus={tagOpener} onClose={() => setDialog(null)} />}
    </div>
  );
}

type DeviceDialog = "script" | "wake" | "maintenance" | "move" | "tags";

// What to do with the device, beside its name: connect (or wake it), open a
// terminal, its files or a tool, and everything else in a menu.
function DeviceActionsBar({ agent }: { agent: Agent }) {
  const { can, inventory, remote, deletingId } = useWorkspace();
  const { connect, dialog: connectDialog } = useConnectFlow();
  const [dialog, setDialog] = useState<DeviceDialog | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const open = (next: DeviceDialog, from: HTMLElement | null) => {
    opener.current = from;
    setDialog(next);
  };
  const online = agent.connected && inventory.connection !== "offline";
  const busy = remote.connectingId === agent.id || remote.closingId === agent.id || deletingId === agent.id;
  const canConsole = can("sessions.connect");
  const canBackground = can("sessions.connect_background") && hasBackgroundDesktop(agent);
  const canTerminal = can("terminal.connect") || can("terminal.connect_system");
  const tools = TOOLS.filter((tool) => canViewTool(can, tool));

  return (
    <>
      <HeaderActions>
        {online && (canConsole || canBackground) && (
          <ConnectMenu agent={agent} console={canConsole} background={canBackground} busy={busy} onConnect={(background) => connect(agent, background)} />
        )}
        {!agent.connected && can("devices.wake") && (
          <button type="button" className="primary-button" onClick={(event) => open("wake", event.currentTarget)} aria-haspopup="dialog"><Power size={15} aria-hidden="true" />Wake</button>
        )}
        {online && canTerminal && (
          <a className="secondary-button" href={terminalPagePath(agent.id)} target="_blank" rel="noreferrer" aria-label={`Open a terminal on ${agent.name} in a new tab`}><Terminal size={15} aria-hidden="true" /><span className="action-label">Terminal</span></a>
        )}
        {online && can("files.browse") && (
          <a className="secondary-button" href={filesPagePath(agent.id)} target="_blank" rel="noreferrer" aria-label={`Browse the files on ${agent.name} in a new tab`}><FolderOpen size={15} aria-hidden="true" /><span className="action-label">Files</span></a>
        )}
        {online && tools.length > 0 && <ToolsMenu agent={agent} tools={tools} />}
        <MoreMenu agent={agent} busy={busy} onOpen={open} />
      </HeaderActions>
      {dialog === "script" && <RunScriptModal initialAgentId={agent.id} returnFocus={opener} onClose={() => setDialog(null)} />}
      {dialog === "wake" && <WakeDialog agents={[agent]} returnFocus={opener} onClose={() => setDialog(null)} />}
      {dialog === "maintenance" && <StartMaintenanceDialog agents={[agent]} returnFocus={opener} onClose={() => setDialog(null)} />}
      {dialog === "move" && <MoveDeviceDialog agent={agent} returnFocus={opener} onClose={() => setDialog(null)} />}
      {dialog === "tags" && <TagDevicesDialog agents={[agent]} returnFocus={opener} onClose={() => setDialog(null)} />}
      {connectDialog}
    </>
  );
}

// Connects to the console, or to background mode, whichever the user may
// open and the device has; with both, it asks which.
function ConnectMenu({ agent, console, background, busy, onConnect }: {
  agent: Agent;
  console: boolean;
  background: boolean;
  busy: boolean;
  onConnect: (background: boolean) => void;
}) {
  const { open, setOpen, close, container, trigger } = usePopover();
  if (!console || !background) {
    return (
      <button type="button" className="primary-button" disabled={busy} onClick={() => onConnect(!console)}>
        {busy ? <LoaderCircle size={15} className="spin" aria-hidden="true" /> : console ? <Monitor size={15} aria-hidden="true" /> : <Layers size={15} aria-hidden="true" />}
        {console ? "Connect" : "Connect in background"}
      </button>
    );
  }
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className="primary-button" disabled={busy} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "device-connect-menu" : undefined}>
        {busy ? <LoaderCircle size={15} className="spin" aria-hidden="true" /> : <Monitor size={15} aria-hidden="true" />}Connect<ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && (
        <div id="device-connect-menu" className="popover menu" role="group" aria-label={`Connect to ${agent.name}`}>
          <button type="button" onClick={() => { close(); onConnect(false); }}><Monitor size={16} aria-hidden="true" />Console</button>
          <button type="button" onClick={() => { close(); onConnect(true); }}><Layers size={16} aria-hidden="true" />Background</button>
        </div>
      )}
    </div>
  );
}

// The remote tools, each opening in a tab of its own.
function ToolsMenu({ agent, tools }: { agent: Agent; tools: readonly Tool[] }) {
  const { open, setOpen, close, container, trigger } = usePopover();
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className="secondary-button" onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "device-tools-menu" : undefined}>
        <Cog size={15} aria-hidden="true" /><span className="action-label">Tools</span><ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && (
        <div id="device-tools-menu" className="popover menu" role="group" aria-label="Tools">
          {tools.map((tool) => {
            const Icon = TOOL_ICONS[tool];
            const reason = unavailableReason(tool, agent.platform);
            return reason
              ? <button key={tool} type="button" disabled title={reason}><Icon size={16} aria-hidden="true" />{TOOL_LABELS[tool]}</button>
              : <a key={tool} href={toolsPagePath(agent.id, tool)} target="_blank" rel="noreferrer" onClick={close}><Icon size={16} aria-hidden="true" />{TOOL_LABELS[tool]}</a>;
          })}
        </div>
      )}
    </div>
  );
}

// Everything else to do with the device.
function MoreMenu({ agent, busy, onOpen }: { agent: Agent; busy: boolean; onOpen: (dialog: DeviceDialog, opener: HTMLElement | null) => void }) {
  const { can, remote, deleteAgent } = useWorkspace();
  const { open, setOpen, close, container, trigger } = usePopover();
  const choose = (dialog: DeviceDialog) => {
    close();
    onOpen(dialog, trigger.current);
  };
  const online = agent.connected;
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className="icon-button" onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "device-more-menu" : undefined} aria-label={`More actions for ${agent.name}`} title="More">
        <Ellipsis size={18} />
      </button>
      {open && (
        <div id="device-more-menu" className="popover menu" role="group" aria-label={`Actions for ${agent.name}`}>
          {online && can("scripts.run") && <button type="button" disabled={busy} onClick={() => choose("script")} aria-haspopup="dialog"><SquareTerminal size={16} aria-hidden="true" />Run script…</button>}
          {(can("sessions.connect") || can("sessions.close_any")) && <button type="button" disabled={busy || remote.closingId !== null} onClick={() => { close(); void remote.closeSession(agent); }}><Square size={16} aria-hidden="true" />Close active session</button>}
          {can("devices.maintenance") && <button type="button" onClick={() => choose("maintenance")} aria-haspopup="dialog"><Wrench size={16} aria-hidden="true" />{agent.maintenance?.current ? "Add maintenance…" : "Put in maintenance…"}</button>}
          {can("companies.manage") && <button type="button" onClick={() => choose("move")} aria-haspopup="dialog"><Building2 size={16} aria-hidden="true" />Move to company…</button>}
          {can("devices.edit") && <button type="button" onClick={() => choose("tags")} aria-haspopup="dialog"><TagIcon size={16} aria-hidden="true" />Edit tags…</button>}
          <button type="button" onClick={() => { void navigator.clipboard?.writeText(agent.id); close(); }}><Copy size={16} aria-hidden="true" />Copy device ID</button>
          {can("devices.delete") && (
            <>
              <hr />
              <button type="button" className="danger" disabled={busy} onClick={() => { close(); void deleteAgent(agent); }}><Trash2 size={16} aria-hidden="true" />Delete device</button>
            </>
          )}
        </div>
      )}
    </div>
  );
}
