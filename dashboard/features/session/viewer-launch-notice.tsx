
import { ExternalLink, LoaderCircle, X } from "lucide-react";
import { useEffect, useState } from "react";
import { viewerPath } from "../remote/links";
import { useViewerChoice } from "./viewer-choice";
import type { ViewerLaunch } from "./use-remote-handoff";
import { useViewerPlatform } from "./use-viewer-platform";
import { ViewerDownloadLinks } from "./viewer-download-links";

// A notice that the viewer seems to have opened goes away by itself.
const SETTLED_NOTICE_MS = 10_000;

// A failed server request applies to both viewers. After a successful
// request the browser can only guess whether the app opened (viewer-launch.ts).
export function ViewerLaunchNotice({ launch, offline = false, onRetry, onDismiss }: {
  launch: ViewerLaunch;
  // Like Connect, Try again waits until the browser is back online.
  offline?: boolean;
  onRetry: () => void;
  onDismiss: () => void;
}) {
  const platform = useViewerPlatform();
  const { choose, unsupported } = useViewerChoice();
  const [showDownloads, setShowDownloads] = useState(false);
  const settled = launch.phase === "handed-off" || launch.phase === "unknown";

  useEffect(() => {
    if (!settled || showDownloads) return;
    const timer = window.setTimeout(onDismiss, SETTLED_NOTICE_MS);
    return () => window.clearTimeout(timer);
  }, [onDismiss, settled, showDownloads]);

  if (launch.phase === "opening") {
    return (
      <div className="viewer-launch-notice" role="status">
        <LoaderCircle size={16} className="spin" aria-hidden="true" />
        <span>Opening MeshRMM Remote for {launch.agentName}…</span>
      </div>
    );
  }

  if (typeof launch.phase === "object") {
    return (
      <div className="viewer-launch-notice not-detected" role="alert">
        <div className="viewer-launch-body">
          <p><strong>Couldn’t connect to {launch.agentName}.</strong> {launch.phase.error}</p>
          {!offline && <button type="button" className="link-button" onClick={onRetry}>Try again</button>}
        </div>
        <button type="button" className="viewer-launch-dismiss" onClick={onDismiss} aria-label="Dismiss"><X size={16} /></button>
      </div>
    );
  }
  const browser = !unsupported && !offline && (
    <a className={settled ? "link-button" : "primary-button"} href={viewerPath(launch)} target="_blank" rel="noreferrer" onClick={() => choose("browser")}>
      Connect in browser <ExternalLink size={13} aria-hidden="true" />
    </a>
  );
  return (
    <div className={`viewer-launch-notice${settled ? "" : " not-detected"}`} role="status">
      <div className="viewer-launch-body">
        {settled ? (
          <p>Continue in MeshRMM Remote for {launch.agentName}. Didn’t open?</p>
        ) : (
          <p>
            <strong>{launch.phase === "blocked" ? "Your browser blocked the app link." : "MeshRMM Remote hasn’t opened yet."}</strong>{" "}
            If your browser asks to open MeshRMM Remote for {launch.agentName}, choose <strong>Open</strong>.
            {!unsupported && " If you prefer the browser, cancel the prompt first."}
          </p>
        )}
        <div className="viewer-launch-actions">
          {offline ? <span>Check that you and the remote computer are online to try again.</span> : (
            <>
              {browser}
              <button type="button" className="link-button" onClick={() => { choose("app"); onRetry(); }}>Try app again</button>
            </>
          )}
          <button type="button" className="link-button" onClick={() => setShowDownloads((shown) => !shown)} aria-expanded={showDownloads}>Get MeshRMM Remote</button>
        </div>
        {!settled && unsupported && <p className="field-help">{unsupported}</p>}
        {showDownloads && <ViewerDownloadLinks platform={platform} />}
      </div>
      <button type="button" className="viewer-launch-dismiss" onClick={onDismiss} aria-label="Dismiss"><X size={16} /></button>
    </div>
  );
}
