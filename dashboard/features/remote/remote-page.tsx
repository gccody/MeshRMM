import { ArrowLeft, Layers, LoaderCircle, Monitor, MonitorOff } from "lucide-react";
import { type ReactNode, Suspense, lazy, useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { Link, useSearchParams } from "react-router";
import { useDevice } from "../agents/use-devices";
import { ConnectionReasonModal } from "../session/connection-reason-modal";
import { useViewerPlatform } from "../session/use-viewer-platform";
import { ViewerDownloadLinks } from "../session/viewer-download-links";
import { useWorkspace } from "../workspace/workspace-context";
import { unsupportedReason } from "./links";
import "./remote.css";

// The viewer, with its video and WebRTC code, loads only when a session
// starts.
const RemoteView = lazy(() => import("./remote-view"));

type Request = { attempt: number; reason: string };

// Whether this browser can be a viewer never changes while the page is
// open; prerendering and hydration say "checking".
const subscribeNever = () => () => {};
const browserSupport = () => unsupportedReason({ RTCPeerConnection: window.RTCPeerConnection, VideoDecoder: window.VideoDecoder, isSecureContext: window.isSecureContext });
const checking = () => "checking" as const;

// `/remote?id=…`, with `&mode=background` for the background desktop: the
// device's screen in this tab, the browser's own viewer. The session ends
// when the tab closes.
export function RemotePage() {
  const { inventory, account, setPageTitle } = useWorkspace();
  const [searchParams] = useSearchParams();
  const deviceId = searchParams.get("id") ?? "";
  const background = searchParams.get("mode") === "background";
  const agent = useDevice(inventory.devices, deviceId);
  // Why this browser can't be a viewer, or null when it can.
  const support = useSyncExternalStore<string | null>(subscribeNever, browserSupport, checking);
  // Each Connect starts a session of its own.
  const [request, setRequest] = useState<Request | null>(null);
  const [asking, setAsking] = useState(false);
  const approval = account.connection_approval;
  const name = agent?.name;

  useEffect(() => {
    setPageTitle(name ? `${background ? "Background of" : "Remote session on"} ${name}` : null);
    return () => setPageTitle(null);
  }, [background, name, setPageTitle]);

  const connect = useCallback(() => {
    if (approval) setAsking(true);
    else setRequest((current) => ({ attempt: (current?.attempt ?? 0) + 1, reason: "" }));
  }, [approval]);

  // The page connects on opening, once the device is known to be online.
  const connected = agent?.connected ?? false;
  const autoConnected = useRef(false);
  useEffect(() => {
    if (autoConnected.current || !connected || support !== null) return;
    autoConnected.current = true;
    connect();
  }, [connect, connected, support]);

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
  if (!agent || support === "checking") {
    return <div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading the device…</strong></div>;
  }

  const back = <Link to={`/device?id=${encodeURIComponent(agent.id)}`} className="back-link"><ArrowLeft size={15} aria-hidden="true" />{agent.name}</Link>;
  if (support !== null) return <Unsupported reason={support} back={back} />;

  return (
    <>
      {request ? (
        <Suspense fallback={<div className="remote-loading"><LoaderCircle size={18} className="spin" aria-hidden="true" />Loading the viewer…</div>}>
          <RemoteView key={`${request.attempt}:${agent.id}:${background}`} agent={agent} background={background} reason={request.reason} back={back} onConnectAgain={connect} />
        </Suspense>
      ) : (
        <div className="remote-page">
          <div className="device-status">{back}</div>
          <section className="remote-start" aria-labelledby="remote-start-title">
            {background ? <Layers size={22} aria-hidden="true" /> : <Monitor size={22} aria-hidden="true" />}
            <h2 id="remote-start-title">{background ? "Connect to the background desktop" : "Connect to the screen"}</h2>
            <p>{agent.name}’s {background ? "background desktop" : "screen"} in this tab. The session ends when you close it.</p>
            {!agent.connected && <p role="status" className="remote-offline">The device is offline. You can connect once it’s back online.</p>}
            <button type="button" className="primary-button" disabled={!agent.connected} onClick={connect}>
              {background ? <Layers size={16} aria-hidden="true" /> : <Monitor size={16} aria-hidden="true" />}Connect
            </button>
          </section>
        </div>
      )}
      {asking && (
        <ConnectionReasonModal
          agentName={agent.name}
          background={background}
          onCancel={() => setAsking(false)}
          onConnect={(reason) => {
            setAsking(false);
            setRequest((current) => ({ attempt: (current?.attempt ?? 0) + 1, reason }));
          }}
        />
      )}
    </>
  );
}

// A browser that can't be a viewer, and the app to use instead.
function Unsupported({ reason, back }: { reason: string; back: ReactNode }) {
  const platform = useViewerPlatform();
  return (
    <div className="remote-page">
      <div className="device-status">{back}</div>
      <section className="remote-start" aria-labelledby="remote-unsupported-title">
        <MonitorOff size={22} aria-hidden="true" />
        <h2 id="remote-unsupported-title">This browser can’t show the device</h2>
        <p>{reason}</p>
        <ViewerDownloadLinks platform={platform} />
      </section>
    </div>
  );
}
