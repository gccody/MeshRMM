import {
  Building2,
  ChevronDown,
  Copy,
  Ellipsis,
  Expand,
  FolderOpen,
  Layers,
  Monitor,
  Power,
  Square,
  SquareTerminal,
  Tag as TagIcon,
  Terminal,
  Trash2,
  Wrench,
} from "lucide-react";
import { usePopover } from "../../lib/use-popover";
import { filesPagePath } from "../files/model";
import { terminalPagePath } from "../terminal/model";
import { type Agent, hasBackgroundDesktop } from "./types";

// What the signed-in user may do with a device.
export type DeviceActions = {
  connect: boolean;
  connectBackground: boolean;
  closeSession: boolean;
  runScripts: boolean;
  // Open a terminal as either account.
  terminal: boolean;
  // Browse the device's files.
  files: boolean;
  // Wake offline devices with Wake-on-LAN.
  wake: boolean;
  // Put devices in maintenance and end it.
  maintenance: boolean;
  deliverFiles: boolean;
  delete: boolean;
  enroll: boolean;
  moveCompany: boolean;
  // Add and remove devices' tags.
  editTags: boolean;
};

// What's underway: on this device (connecting, deleting, closing its
// session), or on any (closing a session), and whether the list is current.
export type DeviceState = {
  stale: boolean;
  browserOffline: boolean;
  connecting: boolean;
  background: boolean;
  deleting: boolean;
  closing: boolean;
  anyClosing: boolean;
};

// What a device's row or tile can ask for. Each keeps its identity, so a
// row redraws only when its own device changes.
export type DeviceHandlers = {
  onRemote: (agent: Agent) => void;
  onRemoteBackground: (agent: Agent) => void;
  onCloseSession: (agent: Agent) => void;
  onDelete: (agent: Agent) => void;
  onRunScript: (agent: Agent, opener: HTMLElement) => void;
  onWake: (agents: Agent[], opener: HTMLElement) => void;
  onMaintenance: (agents: Agent[], opener: HTMLElement) => void;
  onMove: (agent: Agent, opener: HTMLElement) => void;
  onEditTags: (agents: Agent[], opener: HTMLElement) => void;
  onShowScreen: (agent: Agent, opener: HTMLElement) => void;
};

export type DeviceTone = "online" | "updating" | "offline";

export const deviceTone = (agent: Agent): DeviceTone => agent.connected ? "online" : agent.updating_to ? "updating" : "offline";

export const toneLabel = (agent: Agent) => agent.connected ? "Online" : agent.updating_to ? `Updating to ${agent.updating_to}` : "Offline";

// The device's own page, with its resource usage.
export const devicePath = (agent: Pick<Agent, "id">) => `/device?id=${encodeURIComponent(agent.id)}`;

// What the user can do with the device right now.
export function deviceAbilities(agent: Agent, allowed: DeviceActions, state: DeviceState) {
  const busy = state.connecting || state.deleting || state.closing;
  const reachable = agent.connected && !state.browserOffline && !busy;
  const connectActions = hasBackgroundDesktop(agent) ? allowed : { ...allowed, connectBackground: false };
  return {
    busy,
    connectActions,
    canConnect: reachable && (connectActions.connect || connectActions.connectBackground),
    canRunScripts: reachable && allowed.runScripts,
    canOpenTerminal: reachable && allowed.terminal,
  };
}

// Terminals open in a tab of their own, so several devices' can stay open
// side by side while the devices list stays here.
export function TerminalLink({ agent, className }: { agent: Agent; className: string }) {
  return (
    <a className={className} href={terminalPagePath(agent.id)} target="_blank" rel="noreferrer" aria-label={`Open a terminal on ${agent.name} in a new tab`}>
      <Terminal size={15} aria-hidden="true" />Terminal
    </a>
  );
}

// Connects to the console, or to background mode, whichever the user may
// open and the device has. With both allowed it asks which.
export function ConnectButton({ agent, allowed, stale, className, onRemote, onRemoteBackground }: {
  agent: Agent;
  allowed: DeviceActions;
  stale: boolean;
  className: string;
  onRemote: (agent: Agent) => void;
  onRemoteBackground: (agent: Agent) => void;
}) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const menuId = `connect-menu-${agent.id}`;
  // The handoff API checks the device itself, so a stale list only warns.
  const title = stale ? "Status may be out of date" : undefined;

  if (!allowed.connect || !allowed.connectBackground) {
    const background = !allowed.connect;
    return (
      <button type="button" className={className} title={title} onClick={() => (background ? onRemoteBackground : onRemote)(agent)} aria-label={background ? `Connect to ${agent.name} in background` : `Connect to ${agent.name}`}>
        {background ? <Layers size={15} aria-hidden="true" /> : <Monitor size={15} aria-hidden="true" />}Connect
      </button>
    );
  }

  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className={className} title={title} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? menuId : undefined} aria-label={`Connect to ${agent.name}`}>
        <Monitor size={15} aria-hidden="true" />Connect<ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && (
        <div id={menuId} className="popover menu" role="group" aria-label={`Connect to ${agent.name}`}>
          <button type="button" onClick={() => { close(); onRemote(agent); }}><Monitor size={16} aria-hidden="true" />Console</button>
          <button type="button" onClick={() => { close(); onRemoteBackground(agent); }}><Layers size={16} aria-hidden="true" />Background</button>
        </div>
      )}
    </div>
  );
}

// Everything else to do with one device. `scripts` adds running a script,
// for a row with no button of its own for it; `screen` offers its screen
// image full size.
export function DeviceMenu({ agent, allowed, state, scripts, screen, handlers }: {
  agent: Agent;
  allowed: DeviceActions;
  state: DeviceState;
  scripts: boolean;
  screen: boolean;
  handlers: DeviceHandlers;
}) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const menuId = `device-menu-${agent.id}`;
  // A chosen item's dialog gives focus back to the menu's trigger.
  const choose = (action: (opener: HTMLElement) => void) => {
    close();
    if (trigger.current) action(trigger.current);
  };
  // Working with the device comes first, then managing it.
  const working = scripts || screen || allowed.closeSession || (agent.connected ? allowed.terminal || allowed.files : allowed.wake);

  return (
    <div className="popover-anchor device-menu" ref={container}>
      <button ref={trigger} type="button" className="icon-button ghost" onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? menuId : undefined} aria-label={`More actions for ${agent.name}`}>
        <Ellipsis size={18} />
      </button>
      {open && (
        <div id={menuId} className="popover menu" role="group" aria-label={`Actions for ${agent.name}`}>
          {scripts && <button type="button" onClick={() => choose((opener) => handlers.onRunScript(agent, opener))} aria-haspopup="dialog"><SquareTerminal size={16} aria-hidden="true" />Run script…</button>}
          {allowed.terminal && agent.connected && <a href={terminalPagePath(agent.id)} target="_blank" rel="noreferrer" onClick={close}><Terminal size={16} aria-hidden="true" />Open terminal</a>}
          {allowed.files && agent.connected && <a href={filesPagePath(agent.id)} target="_blank" rel="noreferrer" onClick={close}><FolderOpen size={16} aria-hidden="true" />Browse files</a>}
          {screen && <button type="button" onClick={() => choose((opener) => handlers.onShowScreen(agent, opener))} aria-haspopup="dialog"><Expand size={16} aria-hidden="true" />View screen</button>}
          {allowed.wake && !agent.connected && <button type="button" disabled={state.deleting} onClick={() => choose((opener) => handlers.onWake([agent], opener))} aria-haspopup="dialog"><Power size={16} aria-hidden="true" />Wake device</button>}
          {allowed.closeSession && <button type="button" disabled={state.anyClosing || state.connecting || state.deleting} onClick={() => choose(() => handlers.onCloseSession(agent))}><Square size={16} aria-hidden="true" />Close active session</button>}
          {working && <hr />}
          {allowed.maintenance && <button type="button" disabled={state.deleting} onClick={() => choose((opener) => handlers.onMaintenance([agent], opener))} aria-haspopup="dialog"><Wrench size={16} aria-hidden="true" />{agent.maintenance?.current ? "Maintenance…" : "Put in maintenance…"}</button>}
          {allowed.moveCompany && <button type="button" disabled={state.deleting} onClick={() => choose((opener) => handlers.onMove(agent, opener))} aria-haspopup="dialog"><Building2 size={16} aria-hidden="true" />Move to company…</button>}
          {allowed.editTags && <button type="button" disabled={state.deleting} onClick={() => choose((opener) => handlers.onEditTags([agent], opener))} aria-haspopup="dialog"><TagIcon size={16} aria-hidden="true" />Tags…</button>}
          <button type="button" onClick={() => { void navigator.clipboard?.writeText(agent.id); close(); }}><Copy size={16} aria-hidden="true" />Copy device ID</button>
          {allowed.delete && <button type="button" className="danger" disabled={state.deleting || state.closing} onClick={() => choose(() => handlers.onDelete(agent))}><Trash2 size={16} aria-hidden="true" />Delete device</button>}
        </div>
      )}
    </div>
  );
}
