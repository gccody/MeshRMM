import {
  Activity,
  Circle,
  Hourglass,
  LoaderCircle,
  Maximize,
  MessageSquare,
  Minimize,
  MonitorOff,
  PenLine,
  RotateCw,
  Square,
  Unplug,
  Upload,
} from "lucide-react";
import { type ReactNode, useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { type AuthorizedFetch, RequestError, errorText, expectOk } from "../../lib/http";
import { useLeaveWarning } from "../../lib/use-leave-warning";
import { useNow } from "../../lib/use-now";
import { type RemoteTarget, requestHandoff } from "../session/use-remote-handoff";
import { videoPreferenceKey } from "../session/remote-link";
import { useWorkspace } from "../workspace/workspace-context";
import { formatDuration } from "./diagnostics";
import { CURSORS, DENIED, type DesktopAsking, type SessionBootstrap, askingText, reconnectTitle, restartTitle } from "./model";
import { RemoteSession, type SessionStatus, redeemHandoff } from "./session";
import {
  ConfirmDialog,
  CredentialsMenu,
  DisplayMenu,
  FilesMenu,
  PowerMenu,
  QualityMenu,
  SettingsMenu,
  ToolboxMenu,
  TypeTextMenu,
} from "./session-menus";
import { ChatPanel, ToolsEventDialog, TransfersBar } from "./session-panels";

type Props = {
  agent: RemoteTarget;
  background: boolean;
  reason: string;
  helpRequestId?: string;
  back: ReactNode;
  onConnectAgain: () => void;
};

const wait = (ms: number) => new Promise((resolve) => window.setTimeout(resolve, ms));

// Starts the session: a handoff, which this browser redeems as its viewer.
// A session this browser left a moment ago, by reloading, may still be
// ending, so a device that is busy is asked again twice.
async function openSession(authorizedFetch: AuthorizedFetch, target: Pick<RemoteTarget, "id" | "support">, background: boolean, reason: string, helpRequestId?: string): Promise<SessionBootstrap> {
  for (let attempt = 1; ; attempt += 1) {
    const handoff = await requestHandoff(authorizedFetch, target, background, reason, helpRequestId);
    try {
      return await redeemHandoff(handoff.handoff_token);
    } catch (error) {
      if (attempt >= 3 || !(error instanceof RequestError) || error.code !== "session_in_progress") throw error;
      await wait(attempt * 1_000);
    }
  }
}

// One session with the device, from its handoff to its end; the page keys
// it so that Connect again starts another.
export default function RemoteView({ agent, background, reason, helpRequestId, back, onConnectAgain }: Props) {
  const { account, authorizedFetch } = useWorkspace();
  const { id, name: deviceName, support } = agent;
  const [session] = useState(() => new RemoteSession({
    open: () => openSession(authorizedFetch, { id, support }, background, reason, helpRequestId),
    deviceName,
    videoKey: videoPreferenceKey(window.location.origin, account.user.id, agent, background),
  }));
  const endTimer = useRef<number | undefined>(undefined);
  useEffect(() => {
    window.clearTimeout(endTimer.current);
    session.start();
    const end = () => session.end();
    window.addEventListener("pagehide", end);
    return () => {
      window.removeEventListener("pagehide", end);
      // Development runs each effect twice; only a cleanup that isn't
      // followed by the effect again ends the session.
      endTimer.current = window.setTimeout(end, 0);
    };
  }, [session]);
  return <SessionScreen session={session} agent={agent} back={back} onConnectAgain={onConnectAgain} />;
}

const LEDS: Record<SessionStatus["state"], string> = {
  starting: "updating",
  approval: "updating",
  connecting: "updating",
  streaming: "online",
  restarting: "updating",
  reconnecting: "updating",
  ended: "offline",
};

const STATUS_TEXT: Record<SessionStatus["state"], string> = {
  starting: "Starting the session…",
  approval: "Waiting for approval…",
  connecting: "Connecting…",
  streaming: "Connected",
  restarting: "Restarting…",
  reconnecting: "Reconnecting…",
  ended: "Disconnected",
};

// How long the recording has run.
function RecordingButton({ session, startedAt }: { session: RemoteSession; startedAt: number | null }) {
  const now = useNow(1_000);
  return (
    <button type="button" className="remote-rec" title="Recording. Click to stop and download the video." onClick={() => void session.toggleRecording()}>
      <Circle size={9} aria-hidden="true" />REC{startedAt !== null && <span>{formatDuration(now - startedAt)}</span>}
    </button>
  );
}

function SessionScreen({ session, agent, back, onConnectAgain }: { session: RemoteSession; agent: RemoteTarget; back: ReactNode; onConnectAgain: () => void }) {
  const snapshot = useSyncExternalStore(session.subscribe, session.getSnapshot, session.getSnapshot);
  const { status, settings, chat, tools, maintenance, grant } = snapshot;
  const screen = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement | null>(null);
  const [focused, setFocused] = useState(false);
  const [fullScreen, setFullScreen] = useState(false);
  const [confirmingDisconnect, setConfirmingDisconnect] = useState(false);
  const live = status.state === "streaming";
  const active = status.state !== "ended";
  const activeDisplay = snapshot.displays.find((display) => display.id === snapshot.activeDisplayId);
  const canAnnotate = live && activeDisplay !== undefined && activeDisplay.session !== "Background";

  const attach = useCallback((element: HTMLCanvasElement | null) => {
    canvas.current = element;
    session.attachCanvas(element);
  }, [session]);

  // A device that comes back online is worth trying at once, rather than
  // after the rest of the wait.
  const online = agent.connected;
  useEffect(() => {
    if (online) session.retryNow();
    else session.deviceOffline();
  }, [online, session]);

  // Leaving the page ends the session, so it asks first.
  useLeaveWarning(active, "Leave this page? The remote session will end.");

  useEffect(() => {
    const changed = () => setFullScreen(document.fullscreenElement !== null && document.fullscreenElement === screen.current);
    document.addEventListener("fullscreenchange", changed);
    return () => document.removeEventListener("fullscreenchange", changed);
  }, []);

  // Full screen holds the toolbar too, as the native viewer's window does.
  const toggleFullScreen = async () => {
    const element = screen.current;
    if (!element) return;
    try {
      if (document.fullscreenElement) {
        await document.exitFullscreen();
        return;
      }
      await element.requestFullscreen();
      // Where the browser allows it, keys such as Escape and the browser's
      // own shortcuts go to the device too.
      const keyboard = (navigator as Navigator & { keyboard?: { lock?: () => Promise<void> } }).keyboard;
      await keyboard?.lock?.().catch(() => undefined);
      canvas.current?.focus({ preventScroll: true });
    } catch {
      // The browser refused; the page stays as it was.
    }
  };

  const disconnect = () => {
    if (settings.confirmDisconnect) setConfirmingDisconnect(true);
    else session.end();
  };

  const event = tools.events[0];
  const cursor = !live ? "default" : snapshot.annotating ? "crosshair" : CURSORS[snapshot.cursor];
  useEffect(() => {
    if (canvas.current) canvas.current.style.cursor = cursor;
  }, [cursor]);

  return (
    <div className="remote-page">
      <div className="remote-session" ref={screen} data-fullscreen={fullScreen || undefined}>
        <div className="remote-toolbar">
          {!fullScreen && back}
          <p className="remote-status" role="status">
            <i className={`led ${LEDS[status.state]}`} aria-hidden="true" />
            {STATUS_TEXT[status.state]}
            {live && snapshot.path && (
              <span className="badge badge-muted" title={snapshot.path === "relay" ? "The session goes through this server’s relay." : "The session goes straight to the device."}>
                {snapshot.path === "relay" ? "Relayed" : "Direct"}
              </span>
            )}
            {snapshot.safeMode && <span className="badge badge-warn">Safe Mode</span>}
            {snapshot.bootstrap && (snapshot.viewOnly || !grant.control) && (
              <span className="badge badge-muted" title={grant.control ? "Your keyboard and mouse don’t reach the device." : `${DENIED.control}.`}>View only</span>
            )}
            {maintenance.blackedOut ? (
              <span className="badge badge-warn" title="The device’s screens are black for anyone there.">Screens blacked out</span>
            ) : maintenance.inputBlocked ? (
              <span className="badge badge-warn" title="Only your keyboard and mouse work on the device.">User’s input blocked</span>
            ) : null}
          </p>
          {snapshot.recording.active && <RecordingButton session={session} startedAt={snapshot.recording.startedAt} />}
          {/* Hidden rather than removed while the screen has focus: the toolbar
              keeps its layout, so the screen and the buttons don't move under
              the pointer between pressing and letting go. */}
          {live && grant.control && <span className="remote-hint" data-hidden={focused || undefined}>Click the screen to use the keyboard on it.</span>}
          <span className="remote-actions">
            <span className="remote-tools" role="group" aria-label="View">
              <DisplayMenu session={session} snapshot={snapshot} live={live} />
              <QualityMenu session={session} snapshot={snapshot} active={active} />
            </span>
            {/* None of it is offered to a session that may only view the device. */}
            {grant.control && <span className="remote-tools" role="group" aria-label="Remote computer">
              {!agent.support && <CredentialsMenu session={session} snapshot={snapshot} live={live} />}
              {snapshot.platform === "windows" && (
                <button type="button" className="remote-tool" disabled={!live || snapshot.viewOnly} onClick={() => session.sendSecureAttention()} title="Send Ctrl+Alt+Del, for the sign-in screen or the security options" aria-label="Send Ctrl+Alt+Del">
                  <span className="remote-tool-text">Ctrl+Alt+Del</span>
                </button>
              )}
              {!agent.support && <PowerMenu session={session} snapshot={snapshot} live={live} />}
              <TypeTextMenu session={session} typing={snapshot.typing} disabled={!live || snapshot.viewOnly} denied={grant.clipboard_to_device ? null : DENIED.clipboard_to_device} />
            </span>}
            <span className="remote-tools" role="group" aria-label="Tools">
              <button
                type="button"
                className="remote-tool"
                aria-pressed={snapshot.annotating}
                disabled={!canAnnotate && !snapshot.annotating}
                title={!canAnnotate ? "Annotations are unavailable on the background desktop" : snapshot.annotating ? "Stop annotating and erase the drawing" : "Annotate: drag to draw on the remote screen, right-click to erase"}
                aria-label="Annotate"
                onClick={() => session.setAnnotating(!snapshot.annotating)}
              >
                <PenLine size={15} aria-hidden="true" />
              </button>
              <FilesMenu session={session} snapshot={snapshot} live={live} />
              {!agent.support && <ToolboxMenu session={session} snapshot={snapshot} live={live} />}
              <button
                type="button"
                className="remote-tool"
                aria-pressed={chat.open}
                disabled={!chat.available && !chat.open && chat.messages.length === 0}
                title={!chat.available ? "Chat is unavailable until the agent connects" : chat.unread > 0 ? `Chat: ${chat.unread} unread ${chat.unread === 1 ? "message" : "messages"}` : "Chat"}
                aria-label={chat.unread > 0 ? `Chat, ${chat.unread} unread` : "Chat"}
                onClick={() => session.setChatOpen(!chat.open)}
              >
                <MessageSquare size={15} aria-hidden="true" />
                {chat.unread > 0 && <span className="remote-tool-count" aria-hidden="true">{chat.unread > 99 ? "99+" : chat.unread}</span>}
              </button>
            </span>
            <span className="remote-tools" role="group" aria-label="Viewer">
              <button
                type="button"
                className="remote-tool"
                aria-pressed={snapshot.diagnostics !== null}
                title={settings.shortcuts.diagnostics === "Off" ? "Diagnostics" : `Diagnostics (${settings.shortcuts.diagnostics})`}
                aria-label="Diagnostics"
                onClick={() => session.toggleDiagnostics()}
              >
                <Activity size={15} aria-hidden="true" />
              </button>
              {snapshot.bootstrap && <SettingsMenu session={session} snapshot={snapshot} bootstrap={snapshot.bootstrap} />}
              <button
                type="button"
                className="remote-tool"
                disabled={!live && !fullScreen}
                onClick={() => void toggleFullScreen()}
                title={fullScreen ? "Leave full screen" : "Full screen; press and hold Esc to leave it"}
                aria-label={fullScreen ? "Leave full screen" : "Full screen"}
              >
                {fullScreen ? <Minimize size={15} aria-hidden="true" /> : <Maximize size={15} aria-hidden="true" />}
              </button>
            </span>
            {active && <button type="button" className="danger-button" onClick={disconnect}><Unplug size={15} aria-hidden="true" />Disconnect</button>}
          </span>
        </div>
        {snapshot.notice && (
          <p className={`${snapshot.notice.problem ? "form-error" : "form-notice"} remote-notice`} role={snapshot.notice.problem ? "alert" : "status"}>
            {snapshot.notice.text}
            <button type="button" className="secondary-button" onClick={() => session.dismissNotice()}>Dismiss</button>
          </p>
        )}
        {live && snapshot.asking && <AskingNotice asking={snapshot.asking} />}
        {snapshot.clipboardWaiting && (
          <p className="form-notice remote-notice" role="status">The device copied something. Click its screen to put the copy on this computer’s clipboard.</p>
        )}
        <TransfersBar session={session} transfers={snapshot.transfers} />
        <div className="remote-main">
          <div className="remote-stage" data-state={status.state} data-dragging={snapshot.dragging || undefined}>
            <canvas
              ref={attach}
              className="remote-screen"
              tabIndex={0}
              aria-label={grant.control ? `${agent.name}’s screen. Click it to control the device with the mouse and keyboard.` : `${agent.name}’s screen. ${DENIED.control}.`}
              onFocus={() => setFocused(true)}
              onBlur={() => setFocused(false)}
            />
            {snapshot.dragging && (
              <div className="remote-drop" aria-hidden="true">
                <Upload size={22} />Drop to copy the files to the device, where you let go
              </div>
            )}
            {snapshot.diagnostics && <pre className="remote-diagnostics">{snapshot.diagnostics.join("\n")}</pre>}
            {!live && <StatusOverlay session={session} status={status} agent={agent} onConnectAgain={onConnectAgain} />}
            {live && snapshot.switching !== null && (
              // Goes by itself once the new session's video comes.
              <div className="remote-overlay" role="status">
                <div>
                  <LoaderCircle size={22} className="spin" aria-hidden="true" />
                  <strong>Switching sessions…</strong>
                  <span>{snapshot.switching}</span>
                </div>
              </div>
            )}
          </div>
          {chat.open && <ChatPanel session={session} chat={chat} deviceName={agent.name} />}
        </div>
        {event && <ToolsEventDialog event={event} deviceName={agent.name} onClose={() => session.tools.dismissEvent()} />}
        {confirmingDisconnect && (
          <ConfirmDialog
            id="remote-disconnect"
            title="Disconnect from this device?"
            text="Your remote session will end."
            confirm="Disconnect"
            onCancel={() => setConfirmingDisconnect(false)}
            onConfirm={() => {
              setConfirmingDisconnect(false);
              session.end();
            }}
          />
        )}
      </div>
    </div>
  );
}

const seconds = (ms: number) => Math.max(0, Math.ceil(ms / 1_000));

function duration(ms: number) {
  const total = Math.max(0, Math.floor(ms / 1_000));
  return total < 60 ? `${total} s` : `${Math.floor(total / 60)} min ${total % 60} s`;
}

// Another desktop's user is asked to accept the session, which goes on with
// the display it shows.
function AskingNotice({ asking }: { asking: DesktopAsking }) {
  const now = useNow(500);
  return (
    // A timer isn't read out each second, as a status would be.
    <p className="form-notice remote-notice" role="timer">{askingText(asking, now)}</p>
  );
}

// What the session is doing while there is no video to control.
function StatusOverlay({ session, status, agent, onConnectAgain }: { session: RemoteSession; status: SessionStatus; agent: RemoteTarget; onConnectAgain: () => void }) {
  const now = useNow(500);
  switch (status.state) {
    case "starting":
    case "connecting":
      return (
        <div className="remote-overlay">
          <div>
            <LoaderCircle size={22} className="spin" aria-hidden="true" />
            <strong>{status.state === "starting" ? "Starting the session…" : `Connecting to ${agent.name}…`}</strong>
          </div>
        </div>
      );
    case "approval":
      return (
        <div className="remote-overlay">
          <div>
            <Hourglass size={22} aria-hidden="true" />
            <strong>Waiting for the person at {agent.name} to accept</strong>
            <span>If nobody answers, the connection is {status.refuseUnanswered ? "refused" : "accepted"} in {seconds(status.remainingSeconds * 1_000 - Math.max(0, now - status.receivedAt))} s.</span>
          </div>
        </div>
      );
    case "restarting":
      return (
        <div className="remote-overlay" role="status">
          <div>
            <LoaderCircle size={22} className="spin" aria-hidden="true" />
            <strong>{restartTitle(status.restart)}</strong>
            <span>Keep this tab open. The session will reconnect automatically.</span>
          </div>
        </div>
      );
    case "reconnecting":
      return (
        <div className="remote-overlay">
          <div>
            <LoaderCircle size={22} className="spin" aria-hidden="true" />
            <strong>{reconnectTitle(status.reason, agent.connected, status.restart)}</strong>
            <span>
              Disconnected for {duration(now - status.since)}.{" "}
              {status.retryAt !== null && status.retryAt > now ? `Trying again in ${seconds(status.retryAt - now)} s.` : "Trying again…"}
            </span>
            {status.retryAt !== null && <button type="button" className="secondary-button" onClick={() => session.retryNow()}><RotateCw size={15} aria-hidden="true" />Retry now</button>}
          </div>
        </div>
      );
    case "ended":
      return <EndedOverlay status={status} agent={agent} onConnectAgain={onConnectAgain} />;
    case "streaming":
      return null;
  }
}

function EndedOverlay({ status, agent, onConnectAgain }: { status: Extract<SessionStatus, { state: "ended" }>; agent: RemoteTarget; onConnectAgain: () => void }) {
  const { authorizedFetch, can } = useWorkspace();
  const [closing, setClosing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // A support session has no other technician to end a session of.
  const busy = !agent.support && status.code === "session_in_progress" && (can("sessions.connect") || can("sessions.close_any"));
  // Ends the session the device has, then connects.
  const closeAndConnect = async () => {
    setClosing(true);
    setError(null);
    try {
      await expectOk(await authorizedFetch(`/v1/agents/${encodeURIComponent(agent.id)}/close-session`, { method: "POST" }), "The other session couldn’t be closed.");
      onConnectAgain();
    } catch (closeError) {
      setError(errorText(closeError, "The other session couldn’t be closed."));
      setClosing(false);
    }
  };
  return (
    <div className="remote-overlay">
      <div>
        <MonitorOff size={22} aria-hidden="true" />
        <strong>{status.byUser ? "Session ended" : "Disconnected"}</strong>
        <span>{status.message}</span>
        {error && <span className="remote-error" role="alert">{error}</span>}
        <span className="remote-overlay-actions">
          {busy && (
            <button type="button" className="secondary-button" disabled={closing} onClick={() => void closeAndConnect()}>
              {closing ? <LoaderCircle size={15} className="spin" aria-hidden="true" /> : <Square size={15} aria-hidden="true" />}Close that session and connect
            </button>
          )}
          <button type="button" className="primary-button" disabled={!agent.connected || closing} onClick={onConnectAgain}><RotateCw size={15} aria-hidden="true" />Connect again</button>
        </span>
        {!agent.connected && <span>{agent.support ? "The computer is offline, or the support session is over." : "The device is offline."}</span>}
      </div>
    </div>
  );
}
