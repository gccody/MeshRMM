import { useCallback, useMemo, useRef, useState } from "react";
import {
  Columns3,
  LayoutGrid,
  ListPlus,
  LoaderCircle,
  Monitor,
  Plus,
  Power,
  RefreshCw,
  Rows3,
  Search,
  Send,
  SquareTerminal,
  Tag as TagIcon,
  WifiOff,
  Wrench,
  X,
} from "lucide-react";
import { parseNames } from "../../lib/preferences";
import { usePopover } from "../../lib/use-popover";
import { usePreference } from "../../lib/use-preference";
import { ReviewSelection } from "../device-picker/scope-review";
import { HeaderActions } from "../workspace/header-actions";
import { FieldFilterMenu } from "../custom-fields/field-filter";
import { type FieldDefinition, type FieldFilter, appliesToDevices } from "../custom-fields/model";
import { type TagMatch, tagLookup } from "../tags/model";
import type { DeviceActions, DeviceHandlers } from "./device-actions";
import { DEVICE_COLUMNS, type DeviceColumnId, INITIAL_COLUMNS, parseColumns } from "./device-columns";
import { CompanyFilterMenu, TagFilterMenu } from "./device-filter-menus";
import type { AgentStatusFilter, CompanyFilter, DeviceSort } from "./device-filters";
import { DeviceGrid } from "./device-grid";
import type { DeviceStore } from "./device-store";
import { DeviceTable, type Underway } from "./device-table";
import { ScreenPreview } from "./device-thumbnail";
import type { InventoryConnection, InventoryStatus } from "./inventory-stream";
import { chosenAgents, sortAgents } from "./model";
import type { ThumbnailStore } from "./thumbnails";
import type { Agent, Company, Tag } from "./types";
import { useDeviceCounts, useDeviceLookup, useDevicesUpdated } from "./use-devices";
import "./devices.css";

type InventoryState = {
  devices: DeviceStore;
  thumbnails: ThumbnailStore;
  status: InventoryStatus;
  connection: InventoryConnection;
  error: string | null;
  isRefreshing: boolean;
};

type Props = {
  filteredAgents: readonly Agent[];
  inventory: InventoryState;
  onReconnect: () => void;
  onRefresh: () => void;
  onAddDevice: (opener: HTMLElement) => void;
  companies: readonly Company[];
  tags: readonly Tag[];
  query: string;
  status: AgentStatusFilter;
  company: CompanyFilter;
  // The tags the list shows devices with, and whether they need any or all.
  tagFilter: readonly string[];
  tagMatch: TagMatch;
  sort: DeviceSort;
  connectingId: string | null;
  connectingBackgroundId: string | null;
  deletingId: string | null;
  closingId: string | null;
  allowed: DeviceActions;
  onQueryChange: (query: string) => void;
  onStatusChange: (status: AgentStatusFilter) => void;
  onCompanyChange: (company: CompanyFilter) => void;
  onTagsChange: (tags: string[], match: TagMatch) => void;
  onSortChange: (sort: DeviceSort) => void;
  onClearFilters: () => void;
  // What a device's row or tile can ask for, apart from its screen.
  handlers: Omit<DeviceHandlers, "onShowScreen">;
  // The devices chosen for a job, and what to do with them.
  selection: DeviceSelection;
  // Custom fields: the filter by one, and setting one on the chosen devices.
  fields: FieldControls;
};

export type FieldControls = {
  definitions: readonly FieldDefinition[];
  filter: FieldFilter | null;
  onFilterChange: (filter: FieldFilter | null) => void;
  onSet: (agents: Agent[], opener: HTMLElement) => void;
};

// Devices chosen for a job. `ids` may name devices since removed; only
// those still in the list count.
export type DeviceSelection = {
  ids: ReadonlySet<string>;
  onChange: (agent: Agent, selected: boolean) => void;
  onSelectAll: (agents: readonly Agent[]) => void;
  onClear: () => void;
  onRemoveHidden: (hidden: ReadonlySet<string>) => void;
  onStartJob: (kind: "script" | "file", opener: HTMLElement) => void;
};

type DevicesView = "list" | "grid";
const parseView = (value: string | null): DevicesView => (value === "grid" ? "grid" : "list");

const formatTime = (date: Date | null) =>
  date?.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" }) ?? "";

// Explains why the list may be out of date and offers to reconnect.
function InventoryStrip({ inventory, onReconnect }: { inventory: InventoryState; onReconnect: () => void }) {
  const { status, connection, error } = inventory;
  const lastUpdated = useDevicesUpdated(inventory.devices);
  const offline = connection === "offline";
  const stale = status === "stale";
  // While offline, the failed requests only repeat that.
  const detail = offline ? null : error;
  if (!stale && !detail) return null;
  const time = formatTime(lastUpdated);
  const headline = !stale ? null
    : offline ? `You’re offline. Showing devices as of ${time}.`
    : `Reconnecting. Showing devices as of ${time}.`;
  return (
    <div className="inventory-strip" role="status">
      <WifiOff size={16} aria-hidden="true" />
      <span>{headline}{headline && detail ? " " : null}{detail}</span>
      {!offline && connection !== "live" && <button type="button" className="link-button" onClick={onReconnect}>Reconnect now</button>}
    </div>
  );
}

// Refresh loads nothing while the list is live, so each press turns the icon
// once to show it was heard; a load spins it until done.
function RefreshButton({ refreshing, onRefresh }: { refreshing: boolean; onRefresh: () => void }) {
  const [presses, setPresses] = useState(0);
  return (
    <button type="button" className="icon-button" onClick={() => { setPresses((count) => count + 1); onRefresh(); }} aria-label="Refresh devices" title="Refresh">
      <RefreshCw key={presses} size={16} className={refreshing ? "spin" : presses ? "spin-once" : ""} />
    </button>
  );
}

const FILTERS: { id: AgentStatusFilter; label: string }[] = [
  { id: "all", label: "All" },
  { id: "online", label: "Online" },
  { id: "offline", label: "Offline" },
  { id: "maintenance", label: "Maintenance" },
];

export function AgentOverview({
  filteredAgents,
  inventory,
  onReconnect,
  onRefresh,
  onAddDevice,
  companies,
  tags,
  query,
  status,
  company,
  tagFilter,
  tagMatch,
  sort,
  connectingId,
  connectingBackgroundId,
  deletingId,
  closingId,
  allowed,
  onQueryChange,
  onStatusChange,
  onCompanyChange,
  onTagsChange,
  onSortChange,
  onClearFilters,
  handlers,
  selection,
  fields,
}: Props) {
  const { devices, thumbnails } = inventory;
  const { total, online, maintenance } = useDeviceCounts(devices);
  const counts: Record<AgentStatusFilter, number> = { all: total, online, offline: total - online, maintenance };
  const hasFilters = Boolean(query.trim() || status !== "all" || company || tagFilter.length || fields.filter);
  const deviceFields = fields.definitions.filter(appliesToDevices);
  const hasData = inventory.status !== "loading";
  const [view, setView] = usePreference("devices-view", parseView);
  const [columnList, setColumnList] = usePreference("device-columns", parseColumns);
  const chosenColumns = useMemo(() => parseNames(columnList) as DeviceColumnId[], [columnList]);
  const selectable = allowed.runScripts || allowed.deliverFiles || allowed.wake || allowed.maintenance || allowed.editTags;
  // The chosen devices still in the inventory, found by ID.
  const fleet = useDeviceLookup(devices);
  const chosen = useMemo(() => chosenAgents(selection.ids, fleet), [fleet, selection.ids]);
  // Looked up by every row drawn, so built once, not once a row.
  const companyNames = useMemo(() => new Map(companies.map((candidate) => [candidate.id, candidate.name])), [companies]);
  const tagsFor = useMemo(() => tagLookup(tags), [tags]);
  const shown = useMemo(
    () => sortAgents(filteredAgents, sort, companyNames),
    // The URL's sort is parsed afresh each render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [filteredAgents, sort.key, sort.descending, companyNames],
  );

  // The device whose screen is shown full size, and the menu that asked.
  // It stays open while its row scrolls away, and closes if its device
  // leaves the list.
  const [previewId, setPreviewId] = useState<string | null>(null);
  const previewOpener = useRef<HTMLElement | null>(null);
  const previewed = previewId === null ? undefined : filteredAgents.find((agent) => agent.id === previewId);
  if (previewId !== null && !previewed) setPreviewId(null);
  const onShowScreen = useCallback((agent: Agent, opener: HTMLElement) => {
    previewOpener.current = opener;
    setPreviewId(agent.id);
  }, []);
  const rowHandlers = useMemo<DeviceHandlers>(() => ({ ...handlers, onShowScreen }), [handlers, onShowScreen]);
  const tableSelection = useMemo(() => (selectable ? selection : null), [selectable, selection]);
  const underway: Underway = {
    stale: inventory.status === "stale",
    browserOffline: inventory.connection === "offline",
    connectingId,
    connectingBackgroundId,
    deletingId,
    closingId,
  };

  return (
    <>
      {allowed.enroll && (
        <HeaderActions>
          <button type="button" className="primary-button" onClick={(event) => onAddDevice(event.currentTarget)} aria-haspopup="dialog"><Plus size={16} /> Add device</button>
        </HeaderActions>
      )}

      <div className="device-toolbar">
        <label className="search-field device-search">
          <Search size={15} aria-hidden="true" />
          <input type="search" aria-label="Search devices" value={query} onChange={(event) => onQueryChange(event.target.value)} placeholder="Search name, IP, serial, tag…" title="Searches names, tags, operating systems, models, serial numbers and IP addresses" />
        </label>
        <div className="segmented" role="group" aria-label="Show devices">
          {FILTERS.filter(({ id }) => id !== "maintenance" || maintenance > 0 || status === "maintenance").map(({ id, label }) => (
            <button key={id} type="button" aria-pressed={status === id} onClick={() => onStatusChange(id)}>
              {id === "maintenance" ? <Wrench size={13} aria-hidden="true" /> : id !== "all" && <i className={`led ${id}`} aria-hidden="true" />}{label}<span>{hasData ? counts[id] : "–"}</span>
            </button>
          ))}
        </div>
        {(companies.length > 0 || company) && <CompanyFilterMenu companies={companies} company={company} onChange={onCompanyChange} />}
        {(tags.length > 0 || tagFilter.length > 0) && <TagFilterMenu tags={tags} chosen={tagFilter} match={tagMatch} onChange={onTagsChange} />}
        {(deviceFields.length > 0 || fields.filter) && <FieldFilterMenu fields={deviceFields} filter={fields.filter} onChange={fields.onFilterChange} />}
        {hasFilters && <button type="button" className="link-button clear-filters" onClick={onClearFilters}><X size={14} aria-hidden="true" />Clear</button>}
        <span className="device-toolbar-end">
          {hasData && hasFilters && <span className="device-count" role="status">{shown.length} of {total}</span>}
          <RefreshButton refreshing={inventory.isRefreshing} onRefresh={onRefresh} />
          {view === "list" && <ColumnsMenu chosen={chosenColumns} onChange={(next) => setColumnList(next.join(","))} />}
          <div className="segmented icons" role="group" aria-label="Show as">
            <button type="button" aria-pressed={view === "list"} onClick={() => setView("list")} title="List" aria-label="List"><Rows3 size={15} aria-hidden="true" /></button>
            <button type="button" aria-pressed={view === "grid"} onClick={() => setView("grid")} title="Screens" aria-label="Screens"><LayoutGrid size={15} aria-hidden="true" /></button>
          </div>
        </span>
      </div>

      <InventoryStrip inventory={inventory} onReconnect={onReconnect} />
      {selectable && chosen.length > 0 && <SelectionBar allowed={allowed} selection={selection} shown={shown} chosen={chosen} onWake={handlers.onWake} onMaintenance={handlers.onMaintenance} onEditTags={handlers.onEditTags} onSetField={deviceFields.length > 0 ? fields.onSet : null} />}

      {shown.length > 0 ? (
        view === "list"
          ? <DeviceTable agents={shown} chosenColumns={chosenColumns} sort={sort} onSort={onSortChange} companyNames={companyNames} tagsFor={tagsFor} devices={devices} allowed={allowed} selection={tableSelection} underway={underway} handlers={rowHandlers} />
          : <DeviceGrid agents={shown} companyNames={companyNames} tagsFor={tagsFor} devices={devices} thumbnails={thumbnails} allowed={allowed} selection={tableSelection} underway={underway} handlers={rowHandlers} />
      ) : (
        <div className="empty-state">
          {!hasData ? <LoaderCircle size={22} className="spin" aria-hidden="true" /> : <Monitor size={22} aria-hidden="true" />}
          <strong>{!hasData ? "Connecting to your devices…" : hasFilters ? "No matching devices" : "No devices yet"}</strong>
          {hasData && !hasFilters && (allowed.enroll ? (
            <>
              <span>Install the MeshRMM Agent on a Windows, macOS or Linux computer to manage it here.</span>
              <button type="button" className="primary-button" onClick={(event) => onAddDevice(event.currentTarget)} aria-haspopup="dialog"><Plus size={16} /> Add your first device</button>
            </>
          ) : <span>Ask an administrator to add a computer.</span>)}
          {hasFilters && <button className="secondary-button" onClick={onClearFilters}>Clear filters</button>}
        </div>
      )}
      {previewed && <ScreenPreview agent={previewed} store={thumbnails} returnFocus={previewOpener} onClose={() => setPreviewId(null)} />}
    </>
  );
}

// Which of the table's optional columns to show.
function ColumnsMenu({ chosen, onChange }: { chosen: readonly DeviceColumnId[]; onChange: (columns: DeviceColumnId[]) => void }) {
  const { open, setOpen, container, trigger } = usePopover();
  const toggle = (id: DeviceColumnId, on: boolean) => onChange(DEVICE_COLUMNS.map((column) => column.id).filter((candidate) => (candidate === id ? on : chosen.includes(candidate))));
  return (
    <div className="popover-anchor columns-control" ref={container}>
      <button ref={trigger} type="button" className="icon-button" onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "device-columns-menu" : undefined} aria-label="Columns" title="Columns">
        <Columns3 size={16} aria-hidden="true" />
      </button>
      {open && (
        <div id="device-columns-menu" className="popover menu columns-menu" role="group" aria-label="Columns">
          <p className="menu-label">Columns</p>
          {DEVICE_COLUMNS.map((column) => (
            <label key={column.id} className="menu-check">
              <input type="checkbox" checked={chosen.includes(column.id)} onChange={(event) => toggle(column.id, event.target.checked)} />
              {column.label}
            </label>
          ))}
          <hr />
          <button type="button" onClick={() => onChange([...INITIAL_COLUMNS])}>Reset columns</button>
          <p className="menu-note">Columns that don’t fit the window are left out.</p>
        </div>
      )}
    </div>
  );
}

// What to do with the chosen devices.
function SelectionBar({ allowed, selection, shown, chosen, onWake, onMaintenance, onEditTags, onSetField }: {
  allowed: DeviceActions;
  selection: DeviceSelection;
  shown: readonly Agent[];
  // The chosen devices still in the inventory.
  chosen: Agent[];
  onWake: (agents: Agent[], opener: HTMLElement) => void;
  onMaintenance: (agents: Agent[], opener: HTMLElement) => void;
  onEditTags: (agents: Agent[], opener: HTMLElement) => void;
  // Null without device fields to set.
  onSetField: ((agents: Agent[], opener: HTMLElement) => void) | null;
}) {
  const shownIds = useMemo(() => new Set(shown.map((agent) => agent.id)), [shown]);
  const allShown = shown.every((agent) => selection.ids.has(agent.id));
  const offline = chosen.filter((agent) => !agent.connected);
  return (
    <div className="selection-bar" role="region" aria-label="Selected devices">
      <ReviewSelection devices={chosen} shown={shownIds} onRemoveHidden={selection.onRemoveHidden} />
      {!allShown && <button type="button" className="link-button" onClick={() => selection.onSelectAll(shown)}>Select all {shown.length} shown</button>}
      <button type="button" className="link-button" onClick={selection.onClear}>Clear</button>
      <span className="selection-actions">
        {allowed.runScripts && <button type="button" className="primary-button" onClick={(event) => selection.onStartJob("script", event.currentTarget)} aria-haspopup="dialog"><SquareTerminal size={15} aria-hidden="true" />Run script</button>}
        {allowed.deliverFiles && <button type="button" className="secondary-button" onClick={(event) => selection.onStartJob("file", event.currentTarget)} aria-haspopup="dialog"><Send size={15} aria-hidden="true" />Send file</button>}
        {allowed.wake && offline.length > 0 && <button type="button" className="secondary-button" onClick={(event) => onWake(offline, event.currentTarget)} aria-haspopup="dialog"><Power size={15} aria-hidden="true" />Wake {offline.length} offline</button>}
        {allowed.maintenance && <button type="button" className="secondary-button" onClick={(event) => onMaintenance(chosen, event.currentTarget)} aria-haspopup="dialog"><Wrench size={15} aria-hidden="true" />Maintenance</button>}
        {allowed.editTags && <button type="button" className="secondary-button" onClick={(event) => onEditTags(chosen, event.currentTarget)} aria-haspopup="dialog"><TagIcon size={15} aria-hidden="true" />Tag</button>}
        {allowed.editTags && onSetField && <button type="button" className="secondary-button" onClick={(event) => onSetField(chosen, event.currentTarget)} aria-haspopup="dialog"><ListPlus size={15} aria-hidden="true" />Set field</button>}
      </span>
    </div>
  );
}
