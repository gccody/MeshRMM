import { Download } from "lucide-react";
import { type MouseEvent, useState } from "react";
import { VIEWER_DOWNLOADS, VIEWER_PLATFORMS, type ViewerPlatform, viewerDownloadProblem } from "./viewer-downloads";

// This computer's build first; every build behind "Other platforms". With no
// detected platform, every build is listed.
export function ViewerDownloadLinks({ platform, withSetup = false }: { platform: ViewerPlatform | null; withSetup?: boolean }) {
  const [problem, setProblem] = useState<string | null>(null);
  // A link downloads its build once the server says it can serve it, and
  // otherwise shows why not. Clicks that open it elsewhere are the browser's.
  const download = (href: string) => (event: MouseEvent<HTMLAnchorElement>) => {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    setProblem(null);
    void viewerDownloadProblem(href)
      .catch(() => null)
      .then((message) => (message ? setProblem(message) : saveDownload(href)));
  };
  const all = (
    <ul className="viewer-download-list">
      {VIEWER_PLATFORMS.map((candidate) => (
        <li key={candidate}>
          <a href={VIEWER_DOWNLOADS[candidate].href} download onClick={download(VIEWER_DOWNLOADS[candidate].href)}>{VIEWER_DOWNLOADS[candidate].label}</a>
          {withSetup && <span>{VIEWER_DOWNLOADS[candidate].setup}</span>}
        </li>
      ))}
    </ul>
  );
  const alert = problem && <p className="form-error" role="alert">{problem}</p>;
  if (!platform) return <div className="viewer-downloads">{all}{alert}</div>;
  const build = VIEWER_DOWNLOADS[platform];
  return (
    <div className="viewer-downloads">
      <a className="viewer-download-primary" href={build.href} download onClick={download(build.href)}><Download size={15} aria-hidden="true" />Download for {build.os}</a>
      {withSetup && <span className="viewer-download-setup">{build.setup}</span>}
      {alert}
      <details className="viewer-download-other">
        <summary>Other platforms</summary>
        {all}
      </details>
    </div>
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
