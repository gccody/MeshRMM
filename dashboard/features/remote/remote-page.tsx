import { ArrowLeft, Layers, LoaderCircle, Monitor, MonitorOff } from "lucide-react";
import { type ReactNode, Suspense, lazy, useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { Link, useSearchParams } from "react-router";
import { useDevice } from "../agents/use-devices";
import { supportName } from "../quick-support/model";
import { useSupportSessions } from "../quick-support/use-support-sessions";
import { ConnectionReasonModal } from "../session/connection-reason-modal";
import type { RemoteTarget } from "../session/use-remote-handoff";
import { useViewerPlatform } from "../session/use-viewer-platform";
import { ViewerDownloadLinks } from "../session/viewer-download-links";
import { VIEW_PATHS } from "../workspace/views";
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

// `/remote?id=…`, with `&mode=background` for the background desktop: a
// device's screen in this tab, the browser's own viewer. The session ends
// when the tab closes. `&request=…` is the claimed help request it answers.
export function RemotePage() {
  const [searchParams] = useSearchParams();
  const deviceId = searchParams.get("id") ?? "";
  const background = searchParams.get("mode") === "background";
  const helpRequestId = searchParams.get("request") ?? undefined;
  const { inventory } = useWorkspace();
  const agent = useDevice(inventory.devices, deviceId);
  if (inventory.hasData && !agent) return <NotFound title="Device not found" text="It may have been deleted." to="/" back="Back to devices" />;
  if (!agent) return <Loading label="Loading the device…" />;
  return <Remote key={agent.id} agent={agent} background={background} helpRequestId={helpRequestId} backTo={`/device?id=${encodeURIComponent(agent.id)}`} backLabel={agent.name} />;
}

// `/support-remote?id=…`: the same for a Quick Support session's computer.
export function SupportRemotePage() {
  const [searchParams] = useSearchParams();
  const supportId = searchParams.get("id") ?? "";
  const { authorizedFetch } = useWorkspace();
  const { sessions, error } = useSupportSessions(authorizedFetch);
  // The latest that was known, for the viewer to stay once the support
  // session is over, and say how it ended.
  const [known, setKnown] = useState<RemoteTarget | null>(null);
  const session = sessions?.find((candidate) => candidate.id === supportId);
  const connected = session?.computer?.online ?? false;
  const name = session?.computer ? supportName(session) : known?.name;
  if (name !== undefined && (known?.name !== name || known.connected !== connected)) setKnown({ id: supportId, name, connected, support: true });
  if (known) return <Remote key={supportId} agent={known} background={false} backTo={VIEW_PATHS["quick-support"]} backLabel="Quick Support" />;
  if (!sessions) return error ? <NotFound title="The support session could not be loaded" text={error} to={VIEW_PATHS["quick-support"]} back="Back to Quick Support" /> : <Loading label="Loading the support session…" />;
  return <NotFound title="Support session not found" text="It may have ended." to={VIEW_PATHS["quick-support"]} back="Back to Quick Support" />;
}

function NotFound({ title, text, to, back }: { title: string; text: string; to: string; back: string }) {
  return (
    <div className="empty-state">
      <MonitorOff size={22} aria-hidden="true" />
      <strong>{title}</strong>
      <span>{text}</span>
      <Link className="secondary-button" to={to}>{back}</Link>
    </div>
  );
}

const Loading = ({ label }: { label: string }) => (
  <div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>{label}</strong></div>
);

function Remote({ agent, background, helpRequestId, backTo, backLabel }: { agent: RemoteTarget; background: boolean; helpRequestId?: string; backTo: string; backLabel: string }) {
  const { account, setPageTitle } = useWorkspace();
  // Why this browser can't be a viewer, or null when it can.
  const support = useSyncExternalStore<string | null>(subscribeNever, browserSupport, checking);
  // Each Connect starts a session of its own.
  const [request, setRequest] = useState<Request | null>(null);
  const [asking, setAsking] = useState(false);
  const approval = account.connection_approval && !helpRequestId;
  const { name, connected } = agent;

  useEffect(() => {
    setPageTitle(`${background ? "Background of" : "Remote session on"} ${name}`);
    return () => setPageTitle(null);
  }, [background, name, setPageTitle]);

  const connect = useCallback(() => {
    if (approval) setAsking(true);
    else setRequest((current) => ({ attempt: (current?.attempt ?? 0) + 1, reason: "" }));
  }, [approval]);

  // The page connects on opening, once the device is known to be online.
  const autoConnected = useRef(false);
  useEffect(() => {
    if (autoConnected.current || !connected || support !== null) return;
    autoConnected.current = true;
    connect();
  }, [connect, connected, support]);

  if (support === "checking") return <Loading label="Loading…" />;

  const back = <Link to={backTo} className="back-link"><ArrowLeft size={15} aria-hidden="true" />{backLabel}</Link>;
  if (support !== null) return <Unsupported reason={support} back={back} />;

  return (
    <>
      {request ? (
        <Suspense fallback={<div className="remote-loading"><LoaderCircle size={18} className="spin" aria-hidden="true" />Loading the viewer…</div>}>
          <RemoteView key={`${request.attempt}:${background}`} agent={agent} background={background} reason={request.reason} helpRequestId={helpRequestId} back={back} onConnectAgain={connect} />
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
