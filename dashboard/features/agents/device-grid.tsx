import { LoaderCircle, Monitor, MonitorOff, SquareTerminal, Wrench } from "lucide-react";
import { memo, useMemo, useRef } from "react";
import { Link } from "react-router";
import { useGridRows, useWindowedRows } from "../../lib/use-windowed-rows";
import { MAINTENANCE_FORMAT } from "../maintenance/device-maintenance";
import { maintenanceLine } from "../maintenance/model";
import { DeviceUsage } from "../metrics/usage-meter";
import { TagChips } from "../tags/tag-chip";
import {
  ConnectButton,
  type DeviceActions,
  type DeviceHandlers,
  DeviceMenu,
  type DeviceState,
  TerminalLink,
  deviceAbilities,
  devicePath,
  deviceTone,
  toneLabel,
} from "./device-actions";
import type { DeviceStore } from "./device-store";
import { useDeviceScreen } from "./device-thumbnail";
import type { TableSelection, Underway } from "./device-table";
import type { ThumbnailStore } from "./thumbnails";
import type { Agent, Tag } from "./types";
import { useDeviceReading } from "./use-devices";

// A tile's height and the gap below it before the first is measured.
const TILE_ESTIMATE = 240;

// The devices as a grid of their screens, as many to a row as fit. Like
// the table, it draws only the rows on screen and one either side; every
// tile is the same height, so every row is.
export function DeviceGrid({ agents, companyNames, tagsFor, devices, thumbnails, allowed, selection, underway, handlers }: {
  agents: readonly Agent[];
  companyNames: ReadonlyMap<string, string>;
  tagsFor: (ids: readonly string[] | undefined) => Tag[];
  devices: DeviceStore;
  thumbnails: ThumbnailStore;
  allowed: DeviceActions;
  selection: TableSelection;
  underway: Underway;
  handlers: DeviceHandlers;
}) {
  const list = useRef<HTMLUListElement>(null);
  const { columns, rowHeight } = useGridRows(list, TILE_ESTIMATE);
  const { first, last } = useWindowedRows({ list }, agents.length, rowHeight, { columns, overscan: 1 });
  const selecting = Boolean(selection?.ids.size);
  return (
    <ul ref={list} className={`device-wall${underway.stale ? " stale" : ""}${selecting ? " selecting" : ""}`} aria-label="Devices">
      {agents.slice(first, last).map((agent, offset) => (
        <DeviceTile
          key={agent.id}
          agent={agent}
          position={first + offset + 1}
          setSize={agents.length}
          companyName={(agent.company_id && companyNames.get(agent.company_id)) || null}
          tagsFor={tagsFor}
          devices={devices}
          thumbnails={thumbnails}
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
    </ul>
  );
}

// Memoised, with props that keep their identity: a device's change, or its
// reading or screen, redraws its own tile and no other.
const DeviceTile = memo(function DeviceTile({ agent, position, setSize, companyName, tagsFor, devices, thumbnails, allowed, selected, onSelect, handlers, ...state }: {
  agent: Agent;
  // Where it is in the grid, which draws only some of its tiles.
  position: number;
  setSize: number;
  companyName: string | null;
  tagsFor: (ids: readonly string[] | undefined) => Tag[];
  devices: DeviceStore;
  thumbnails: ThumbnailStore;
  allowed: DeviceActions;
  selected: boolean | null;
  onSelect?: (agent: Agent, selected: boolean) => void;
  handlers: DeviceHandlers;
} & DeviceState) {
  const thumbnail = useDeviceScreen(thumbnails, agent.id);
  const reading = useDeviceReading(devices, agent.id);
  const tags = useMemo(() => tagsFor(agent.tag_ids), [tagsFor, agent.tag_ids]);
  const { busy, connectActions, canConnect, canRunScripts, canOpenTerminal } = deviceAbilities(agent, allowed, state);
  const tone = deviceTone(agent);
  const maintenance = agent.maintenance?.current;
  const meta = [companyName, agent.system?.os].filter(Boolean).join(" · ");

  // The device's name links to the same page, so the screen is for pointers only.
  return (
    <li className={`device-tile ${tone}${busy ? " busy" : ""}${selected ? " selected" : ""}${maintenance ? " in-maintenance" : ""}`} aria-posinset={position} aria-setsize={setSize}>
      <div className="device-screen">
        {selected !== null && (
          <label className="tile-select" title={selected ? "Selected" : "Select"}>
            <input type="checkbox" checked={selected} onChange={(event) => onSelect?.(agent, event.target.checked)} aria-label={`Select ${agent.name}`} />
          </label>
        )}
        {maintenance && <span className="maintenance-badge" title={maintenanceLine(maintenance, maintenance.starts_at, MAINTENANCE_FORMAT)}><Wrench size={12} aria-hidden="true" />Maintenance</span>}
        <Link className="screen-link" to={devicePath(agent)} tabIndex={-1} aria-hidden="true">
          {thumbnail ? <img src={thumbnail.url} alt="" /> : <span className="screen-blank">{agent.connected ? <Monitor size={24} /> : <MonitorOff size={24} />}</span>}
          {(busy || !agent.connected) && (
            <span className="screen-label">
              {state.connecting ? <><LoaderCircle size={15} className="spin" />{state.background ? "Opening…" : "Connecting…"}</>
                : state.deleting ? <><LoaderCircle size={15} className="spin" />Deleting…</>
                : state.closing ? <><LoaderCircle size={15} className="spin" />Closing…</>
                : agent.updating_to ? `Updating to ${agent.updating_to}`
                : "Offline"}
            </span>
          )}
        </Link>
        {(canConnect || canRunScripts || canOpenTerminal) && (
          <div className="screen-actions">
            {canConnect && <ConnectButton agent={agent} allowed={connectActions} stale={state.stale} className="screen-action" onRemote={handlers.onRemote} onRemoteBackground={handlers.onRemoteBackground} />}
            {canRunScripts && <button type="button" className="screen-action" title="Run a script" onClick={(event) => handlers.onRunScript(agent, event.currentTarget)} aria-haspopup="dialog" aria-label={`Run a script on ${agent.name}`}><SquareTerminal size={15} aria-hidden="true" />Scripts</button>}
            {canOpenTerminal && <TerminalLink agent={agent} className="screen-action" />}
          </div>
        )}
      </div>
      <div className="device-details">
        <div className="device-meta">
          <i className={`led ${tone}`} aria-hidden="true" />
          <strong title={agent.name}><Link to={devicePath(agent)}>{agent.name}</Link></strong>
          <span className="sr-only">{toneLabel(agent)}{maintenance ? `, in maintenance: ${maintenance.reason}` : ""}</span>
          <DeviceMenu agent={agent} allowed={allowed} state={state} scripts={false} screen={Boolean(thumbnail)} handlers={handlers} />
        </div>
        {meta && <p className="device-line" title={meta}>{meta}</p>}
        {tags.length > 0 && <div className="device-tags"><TagChips tags={tags} limit={2} /></div>}
        {reading && agent.connected && <DeviceUsage reading={reading} />}
      </div>
    </li>
  );
});
