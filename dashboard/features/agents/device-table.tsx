import { ArrowDown, ArrowUp, LoaderCircle, Wrench } from "lucide-react";
import { type RefObject, memo, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router";
import { useGridRows, useWindowedRows } from "../../lib/use-windowed-rows";
import { MAINTENANCE_FORMAT } from "../maintenance/device-maintenance";
import { maintenanceLine } from "../maintenance/model";
import {
  ConnectButton,
  type DeviceActions,
  type DeviceHandlers,
  DeviceMenu,
  type DeviceState,
  deviceAbilities,
  devicePath,
  deviceTone,
  toneLabel,
} from "./device-actions";
import { type CellContext, DEVICE_COLUMNS, type DeviceColumn, type DeviceColumnId, fittingColumns } from "./device-columns";
import { DEFAULT_DEVICE_SORT, type DeviceSort, type DeviceSortKey } from "./device-filters";
import type { DeviceStore } from "./device-store";
import type { Agent, Tag } from "./types";

// A row's height before the first is measured.
const ROW_ESTIMATE = 41;

// The widths every row needs whatever its columns: the checkbox, the name
// at its narrowest, and the actions.
const SELECT_WIDTH = 36;
const NAME_WIDTH = 220;
const ACTIONS_WIDTH = 160;

// The chosen devices, and choosing them; null when the user can do nothing
// with several at once.
export type TableSelection = {
  ids: ReadonlySet<string>;
  onChange: (agent: Agent, selected: boolean) => void;
  onSelectAll: (agents: readonly Agent[]) => void;
  onClear: () => void;
} | null;

// What's underway, by device.
export type Underway = {
  stale: boolean;
  browserOffline: boolean;
  connectingId: string | null;
  connectingBackgroundId: string | null;
  deletingId: string | null;
  closingId: string | null;
};

// The devices as a table, one row each. It draws only the rows on screen and
// a few either side, so a fleet of a hundred thousand scrolls as easily as a
// few; the body's padding stands in for the rest. Columns the window has no
// room for are left out, lowest priority first; the company and operating
// system, if left out, move under the name.
export function DeviceTable({ agents, chosenColumns, sort, onSort, companyNames, tagsFor, devices, allowed, selection, underway, handlers }: {
  agents: readonly Agent[];
  chosenColumns: readonly DeviceColumnId[];
  sort: DeviceSort;
  onSort: (sort: DeviceSort) => void;
  companyNames: ReadonlyMap<string, string>;
  tagsFor: (ids: readonly string[] | undefined) => Tag[];
  devices: DeviceStore;
  allowed: DeviceActions;
  selection: TableSelection;
  underway: Underway;
  handlers: DeviceHandlers;
}) {
  const table = useRef<HTMLDivElement>(null);
  const body = useRef<HTMLDivElement>(null);
  const width = useWidth(table);
  const selectable = selection !== null;
  const selectWidth = selectable ? SELECT_WIDTH : 0;
  const compact = width < selectWidth + NAME_WIDTH + ACTIONS_WIDTH;
  // The menu alone needs 48 px. Leave room for the split Connect button
  // only for accounts that can use it, with just its icons on small screens.
  const actionsWidth = allowed.connect || allowed.connectBackground ? (compact ? 112 : ACTIONS_WIDTH) : 48;
  const fixed = selectWidth + NAME_WIDTH + actionsWidth;
  const visibleKey = fittingColumns(chosenColumns, width - fixed).map((column) => column.id).join(",");
  // The same arrays while the same columns show, so the rows don't redraw.
  const visible = useMemo(() => {
    const ids = new Set(visibleKey.split(","));
    return DEVICE_COLUMNS.filter((column) => ids.has(column.id));
  }, [visibleKey]);
  const moved = useMemo(() => (["company", "os"] as const).filter((id) => chosenColumns.includes(id) && !visibleKey.split(",").includes(id)), [chosenColumns, visibleKey]);
  const { rowHeight } = useGridRows(body, ROW_ESTIMATE);
  const { first, last } = useWindowedRows({ list: body }, agents.length, rowHeight, { overscan: 8 });

  // The columns' widths, set directly: the site's content security policy
  // keeps style attributes out of the markup.
  const template = [selectable ? `${SELECT_WIDTH}px` : null, `minmax(${visible.length ? NAME_WIDTH - 20 : 0}px, 2fr)`, ...visible.map((column) => column.track), `${actionsWidth}px`].filter(Boolean).join(" ");
  useLayoutEffect(() => {
    table.current?.style.setProperty("--device-columns", template);
  }, [template]);

  const shownSelected = selection ? agents.filter((agent) => selection.ids.has(agent.id)).length : 0;
  return (
    <div ref={table} className={`device-table${compact ? " compact-actions" : ""}${moved.length ? " two-line" : ""}${underway.stale ? " stale" : ""}`} role="table" aria-label="Devices" aria-rowcount={agents.length + 1}>
      <div className="device-table-head" role="rowgroup">
        <div className="device-row" role="row" aria-rowindex={1}>
          {selection && (
            <span className="cell-select" role="columnheader">
              <SelectAll shown={agents.length} selected={shownSelected} onChange={(all) => (all ? selection.onSelectAll(agents) : selection.onClear())} />
            </span>
          )}
          <SortHeader label="Name" sortKey="name" sort={sort} onSort={onSort} className="cell-name" />
          {visible.map((column) => column.sort
            ? <SortHeader key={column.id} label={column.label} sortKey={column.sort} sort={sort} onSort={onSort} className={`cell-${column.id}`} />
            : <span key={column.id} className={`cell-${column.id}`} role="columnheader">{column.label}</span>)}
          <span className="cell-actions" role="columnheader"><span className="sr-only">Actions</span></span>
        </div>
      </div>
      <div ref={body} className="device-table-body" role="rowgroup">
        {agents.slice(first, last).map((agent, offset) => (
          <DeviceRow
            key={agent.id}
            agent={agent}
            rowIndex={first + offset + 2}
            columns={visible}
            moved={moved}
            companyName={(agent.company_id && companyNames.get(agent.company_id)) || null}
            tagsFor={tagsFor}
            devices={devices}
            allowed={allowed}
            selected={selection ? selection.ids.has(agent.id) : null}
            onSelect={selection?.onChange}
            stale={underway.stale}
            browserOffline={underway.browserOffline}
            connecting={underway.connectingId === agent.id}
            background={underway.connectingBackgroundId === agent.id}
            deleting={underway.deletingId === agent.id}
            closing={underway.closingId === agent.id}
            anyClosing={underway.closingId !== null}
            handlers={handlers}
          />
        ))}
      </div>
    </div>
  );
}

// The table's width, followed as the window or the sidebar changes it.
function useWidth(ref: RefObject<HTMLElement | null>) {
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const node = ref.current;
    if (!node) return;
    setWidth(node.clientWidth);
    const observer = new ResizeObserver(() => setWidth(node.clientWidth));
    observer.observe(node);
    return () => observer.disconnect();
  }, [ref]);
  return width;
}

// Ticks every device shown, or none; part-ticked while some are.
function SelectAll({ shown, selected, onChange }: { shown: number; selected: number; onChange: (all: boolean) => void }) {
  const box = useRef<HTMLInputElement>(null);
  const all = shown > 0 && selected === shown;
  useEffect(() => {
    if (box.current) box.current.indeterminate = selected > 0 && !all;
  }, [selected, all]);
  return <input ref={box} type="checkbox" checked={all} disabled={shown === 0} onChange={() => onChange(!all)} aria-label={all ? "Clear the selection" : `Select all ${shown} shown`} />;
}

// A column heading that sorts by it: first one way, then the other, then
// back to the list's own order.
function SortHeader({ label, sortKey, sort, onSort, className }: {
  label: string;
  sortKey: DeviceSortKey;
  sort: DeviceSort;
  onSort: (sort: DeviceSort) => void;
  className: string;
}) {
  const current = sort.key === sortKey;
  const next = !current ? { key: sortKey, descending: false } : !sort.descending ? { key: sortKey, descending: true } : DEFAULT_DEVICE_SORT;
  return (
    <span className={className} role="columnheader" aria-sort={current ? (sort.descending ? "descending" : "ascending") : undefined}>
      <button type="button" className="sort-button" onClick={() => onSort(next)}>
        {label}{current && (sort.descending ? <ArrowDown size={13} aria-hidden="true" /> : <ArrowUp size={13} aria-hidden="true" />)}
      </button>
    </span>
  );
}

// Memoised, with props that keep their identity: a device's change, or its
// reading, redraws its own row and no other.
const DeviceRow = memo(function DeviceRow({ agent, rowIndex, columns, moved, companyName, tagsFor, devices, allowed, selected, onSelect, handlers, ...state }: {
  agent: Agent;
  rowIndex: number;
  columns: readonly DeviceColumn[];
  // The company and operating system, when their columns don't fit.
  moved: readonly ("company" | "os")[];
  companyName: string | null;
  tagsFor: (ids: readonly string[] | undefined) => Tag[];
  devices: DeviceStore;
  allowed: DeviceActions;
  // Whether it's chosen; null when nothing can be done with several at once.
  selected: boolean | null;
  onSelect?: (agent: Agent, selected: boolean) => void;
  handlers: DeviceHandlers;
} & DeviceState) {
  const tags = useMemo(() => tagsFor(agent.tag_ids), [tagsFor, agent.tag_ids]);
  const { busy, connectActions, canConnect } = deviceAbilities(agent, allowed, state);
  const tone = deviceTone(agent);
  const maintenance = agent.maintenance?.current;
  const context: CellContext = { agent, companyName, tags, devices };
  const below = moved.map((id) => (id === "company" ? companyName : agent.system?.os)).filter(Boolean).join(" · ");

  return (
    <div className={`device-row ${tone}${selected ? " selected" : ""}`} role="row" aria-rowindex={rowIndex}>
      {selected !== null && (
        <span className="cell-select" role="cell">
          <input type="checkbox" checked={selected} onChange={(event) => onSelect?.(agent, event.target.checked)} aria-label={`Select ${agent.name}`} />
        </span>
      )}
      <span className="cell-name" role="cell">
        <i className={`led ${tone}`} aria-hidden="true" />
        <span className="name-stack">
          <span className="name-line">
            <Link to={devicePath(agent)} title={agent.name}>{agent.name}</Link>
            <span className="sr-only">, {toneLabel(agent)}</span>
            {maintenance && <span className="badge badge-warn" title={maintenanceLine(maintenance, maintenance.starts_at, MAINTENANCE_FORMAT)}><Wrench size={11} aria-hidden="true" />Maintenance</span>}
            {tone === "updating" && <span className="badge badge-muted" title={`Updating to ${agent.updating_to}`}>Updating</span>}
            {busy && (
              <span className="row-busy" role="status">
                <LoaderCircle size={13} className="spin" aria-hidden="true" />
                {state.connecting ? (state.background ? "Opening…" : "Connecting…") : state.deleting ? "Deleting…" : "Closing…"}
              </span>
            )}
          </span>
          {moved.length > 0 && <span className="device-sub" title={below}>{below || "—"}</span>}
        </span>
      </span>
      {columns.map((column) => <span key={column.id} className={`cell-${column.id}`} role="cell">{column.cell(context)}</span>)}
      <span className="cell-actions" role="cell">
        {canConnect && <ConnectButton agent={agent} allowed={connectActions} stale={state.stale} className="row-connect" onRemote={handlers.onRemote} onRemoteBackground={handlers.onRemoteBackground} />}
        <DeviceMenu agent={agent} allowed={allowed} state={state} scripts={!busy && agent.connected && !state.browserOffline && allowed.runScripts} screen handlers={handlers} />
      </span>
    </div>
  );
});
