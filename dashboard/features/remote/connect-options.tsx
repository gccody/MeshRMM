import { ExternalLink, Layers, Monitor } from "lucide-react";
import type { Agent } from "../agents/types";
import { remotePagePath } from "./links";

// A Connect menu's entries: the device's console or background desktop, in
// the MeshRMM Remote app or in a tab of this browser.
export function ConnectOptions({ agent, console, background, onApp, onChoose }: {
  agent: Agent;
  console: boolean;
  background: boolean;
  // Connects in the Remote app.
  onApp: (background: boolean) => void;
  // Closes the menu.
  onChoose: () => void;
}) {
  const browser = (inBackground: boolean) => (
    <a href={remotePagePath(agent.id, inBackground)} target="_blank" rel="noreferrer" onClick={onChoose} aria-label={`${inBackground ? "Background" : "Console"} of ${agent.name} in a new browser tab`}>
      {inBackground ? <Layers size={16} aria-hidden="true" /> : <Monitor size={16} aria-hidden="true" />}
      {inBackground ? "Background" : "Console"}
      <ExternalLink size={13} className="menu-trailing" aria-hidden="true" />
    </a>
  );
  return (
    <>
      <p className="menu-label">MeshRMM Remote app</p>
      {console && <button type="button" onClick={() => { onChoose(); onApp(false); }}><Monitor size={16} aria-hidden="true" />Console</button>}
      {background && <button type="button" onClick={() => { onChoose(); onApp(true); }}><Layers size={16} aria-hidden="true" />Background</button>}
      <hr />
      <p className="menu-label">This browser</p>
      {console && browser(false)}
      {background && browser(true)}
    </>
  );
}
