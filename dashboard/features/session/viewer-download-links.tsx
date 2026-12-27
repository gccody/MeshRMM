import { Download } from "lucide-react";
import { type MouseEvent, useState } from "react";
import { CopyField } from "../authentication/copy-field";
import {
  VIEWER_SYSTEMS,
  type ViewerPlatform,
  type ViewerSystem,
  WINDOWS_VIEWER,
  viewerDownloadProblem,
  viewerInstallCommand,
  viewerSystem,
} from "./viewer-downloads";

const SYSTEMS = Object.keys(VIEWER_SYSTEMS) as ViewerSystem[];

// How to install the viewer on this computer, with the other systems behind
// "Other platforms". With no detected platform, every system is listed.
export function ViewerDownloadLinks({ platform }: { platform: ViewerPlatform | null }) {
  const current = platform && viewerSystem(platform);
  const others = (
    <ul className="viewer-download-list">
      {SYSTEMS.filter((system) => system !== current).map((system) => (
        <li key={system}>
          <strong>{VIEWER_SYSTEMS[system]}</strong>
          <InstallStep system={system} />
        </li>
      ))}
    </ul>
  );
  if (!current) return <div className="viewer-downloads">{others}</div>;
  return (
    <div className="viewer-downloads">
      <InstallStep system={current} />
      <details className="viewer-download-other">
        <summary>Other platforms</summary>
        {others}
      </details>
    </div>
  );
}

function InstallStep({ system }: { system: ViewerSystem }) {
  if (system === "windows") return <WindowsDownload />;
  return (
    <div className="viewer-install-command">
      <span className="viewer-download-setup">
        {system === "macos"
          ? <>Open Terminal (press ⌘ and Space, then type <strong>Terminal</strong>), paste this line and press Return.</>
          : "Open a terminal, paste this line and press Enter."}
      </span>
      <CopyField label="Install command" value={viewerInstallCommand(system, window.location.origin)} />
    </div>
  );
}

function WindowsDownload() {
  const [problem, setProblem] = useState<string | null>(null);
  // The link downloads the build once the server says it can serve it, and
  // otherwise shows why not. Clicks that open it elsewhere are the browser's.
  const download = (event: MouseEvent<HTMLAnchorElement>) => {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    setProblem(null);
    void viewerDownloadProblem(WINDOWS_VIEWER)
      .catch(() => null)
      .then((message) => (message ? setProblem(message) : saveDownload(WINDOWS_VIEWER)));
  };
  return (
    <>
      <a className="viewer-download-primary" href={WINDOWS_VIEWER} download onClick={download}><Download size={15} aria-hidden="true" />Download for Windows</a>
      <span className="viewer-download-setup">Open the downloaded file once to install it. You can then delete it.</span>
      {problem && <p className="form-error" role="alert">{problem}</p>}
    </>
  );
}

// Downloads `href` as a link with `download` does.
function saveDownload(href: string) {
  const link = document.createElement("a");
  link.href = href;
  link.download = "";
  document.body.appendChild(link);
  link.click();
  link.remove();
}
