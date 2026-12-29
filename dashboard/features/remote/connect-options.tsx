import { AppWindow, Check, ChevronDown, ExternalLink, Layers, LoaderCircle, Monitor } from "lucide-react";
import { useId } from "react";
import { usePopover } from "../../lib/use-popover";
import type { RemoteTarget } from "../session/use-remote-handoff";
import { useViewerChoice } from "../session/viewer-choice";
import { type Viewer, viewerPath } from "./links";
import "./connect-options.css";

// Only the viewer is remembered. A background session always takes a
// deliberate choice when the technician can also connect to the console.
export function ConnectMenu({ agent, console = true, background = false, busy = false, stale = false, helpRequestId, className = "primary-button", onApp }: {
  agent: RemoteTarget;
  console?: boolean;
  background?: boolean;
  busy?: boolean;
  stale?: boolean;
  helpRequestId?: string;
  className?: string;
  onApp: (background: boolean) => void;
}) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const menuId = useId();
  const { viewer, choose, unsupported } = useViewerChoice();
  if (!console && !background) return null;
  const disabled = busy || !agent.connected;
  const title = !agent.connected ? "The device is offline" : busy ? "Please wait…" : stale ? "Status may be out of date" : undefined;
  const label = `Connect to ${agent.name}${console ? "" : " in the background"}`;
  const start = (choice: Viewer, inBackground: boolean, primary = false) => {
    const browser = choice === "browser";
    const Icon = busy ? LoaderCircle : inBackground ? Layers : browser ? AppWindow : Monitor;
    const destination = browser ? "in a new browser tab" : "in MeshRMM Remote";
    const text = primary ? "Connect" : background ? (inBackground ? "Background" : "Console") : browser ? "This browser" : "MeshRMM Remote app";
    const description = primary ? `${label} ${destination}` : `${inBackground ? "Background" : "Console"} of ${agent.name} ${destination}`;
    const content = (
      <>
        <Icon size={primary ? 15 : 16} className={busy ? "spin" : undefined} aria-hidden="true" />{text}
        {!primary && browser && <ExternalLink size={13} className="menu-trailing" aria-hidden="true" />}
        {!primary && !background && choice === viewer && <Check size={14} aria-label="Default" />}
      </>
    );
    const props = { className: primary ? className : undefined, title: title ?? description, "aria-label": description };
    const select = () => {
      if (open) close();
      choose(choice);
    };
    return browser ? (
      <a {...props} href={disabled ? undefined : viewerPath({ agentId: agent.id, support: agent.support, background: inBackground, helpRequestId })} aria-disabled={disabled} target="_blank" rel="noreferrer" onClick={() => { if (!disabled) select(); }}>{content}</a>
    ) : (
      <button {...props} type="button" disabled={disabled} onClick={() => { select(); onApp(inBackground); }}>{content}</button>
    );
  };
  const choices = (choice: Viewer, name: string) => (
    <>
      {background && <p className="menu-label">{name}{viewer === choice && " · Default"}</p>}
      {console && start(choice, false)}
      {background && start(choice, true)}
    </>
  );
  return (
    <div className="popover-anchor connect-menu" ref={container}>
      {start(viewer, !console, true)}
      <button ref={trigger} type="button" className={`${className} connect-options`} disabled={disabled} onClick={() => setOpen(!open)} aria-expanded={open && !disabled} aria-controls={open && !disabled ? menuId : undefined} aria-label={`Connection options for ${agent.name}`} title={title ?? "Choose a viewer for this and future connections"}>
        <ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && !disabled && (
        <div id={menuId} className="popover menu" role="group" aria-label={label}>
          {choices("app", "MeshRMM Remote app")}
          <hr />
          {unsupported ? <p className="menu-empty">{unsupported}</p> : choices("browser", "This browser")}
        </div>
      )}
    </div>
  );
}
