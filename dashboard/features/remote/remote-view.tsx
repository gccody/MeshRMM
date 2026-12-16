import { ClipboardPaste, Hourglass, Keyboard, LoaderCircle, Maximize, MonitorOff, RotateCw, Settings2, Square, Unplug } from "lucide-react";
import { type FormEvent, type ReactNode, useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { type AuthorizedFetch, RequestError, errorText, expectOk } from "../../lib/http";
import { useNow } from "../../lib/use-now";
import { usePopover } from "../../lib/use-popover";
import type { Agent } from "../agents/types";
import { requestHandoff } from "../session/use-remote-handoff";
import { useWorkspace } from "../workspace/workspace-context";
import {
  CURSORS,
  IDLE_DISCONNECT_MINUTES,
  MAX_TYPED_TEXT_CHARS,
  QUALITY_LABELS,
  QUALITY_ORDER,
  RECONNECT_TITLES,
  type SessionBootstrap,
  displayChoices,
  effective,
  idleLabel,
  typedTextProblem,
} from "./model";
import type { QualityPreset, SessionCloseAction } from "./protocol";
import { RemoteSession, type SessionSnapshot, type SessionStatus, redeemHandoff } from "./session";

type Props = {
  agent: Agent;
  background: boolean;
  reason: string;
  back: ReactNode;
  onConnectAgain: () => void;
};

const wait = (ms: number) => new Promise((resolve) => window.setTimeout(resolve, ms));

// Starts the session: a handoff, which this browser redeems as its viewer.
// A session this browser left a moment ago, by reloading, may still be
// ending, so a device that is busy is asked again twice.
async function openSession(authorizedFetch: AuthorizedFetch, deviceId: string, background: boolean, reason: string): Promise<SessionBootstrap> {
  for (let attempt = 1; ; attempt += 1) {
    const handoff = await requestHandoff(authorizedFetch, deviceId, background, reason);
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
export default function RemoteView({ agent, background, reason, back, onConnectAgain }: Props) {
  const { authorizedFetch } = useWorkspace();
  const deviceId = agent.id;
  const [session] = useState(() => new RemoteSession({ open: () => openSession(authorizedFetch, deviceId, background, reason) }));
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
  reconnecting: "updating",
  ended: "offline",
};

const STATUS_TEXT: Record<SessionStatus["state"], string> = {
  starting: "Starting the session…",
  approval: "Waiting for approval…",
  connecting: "Connecting…",
  streaming: "Connected",
  reconnecting: "Reconnecting…",
  ended: "Disconnected",
};

function SessionScreen({ session, agent, back, onConnectAgain }: { session: RemoteSession; agent: Agent; back: ReactNode; onConnectAgain: () => void }) {
  const snapshot = useSyncExternalStore(session.subscribe, session.getSnapshot, session.getSnapshot);
  const { status, settings } = snapshot;
  const stage = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement | null>(null);
  const [focused, setFocused] = useState(false);
  const live = status.state === "streaming";
  const active = status.state !== "ended";
  const choices = displayChoices(snapshot.displays);

  const attach = useCallback((element: HTMLCanvasElement | null) => {
    canvas.current = element;
    session.attachCanvas(element);
  }, [session]);

  // A device that comes back online is worth trying at once, rather than
  // after the rest of the wait.
  const online = agent.connected;
  useEffect(() => {
    if (online) session.retryNow();
  }, [online, session]);

  // Leaving the page ends the session, so the browser asks first.
  useEffect(() => {
    if (!active) return;
    const warn = (event: BeforeUnloadEvent) => event.preventDefault();
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [active]);

  const fullScreen = async () => {
    const element = stage.current;
    if (!element) return;
    try {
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

  return (
    <div className="remote-page">
      <div className="remote-toolbar">
        {back}
        <p className="remote-status" role="status">
          <i className={`led ${LEDS[status.state]}`} aria-hidden="true" />
          {STATUS_TEXT[status.state]}
          {live && snapshot.path && (
            <span className="badge badge-muted" title={snapshot.path === "relay" ? "The session goes through this server’s relay." : "The session goes straight to the device."}>
              {snapshot.path === "relay" ? "Relayed" : "Direct"}
            </span>
          )}
          {snapshot.safeMode && <span className="badge badge-warn">Safe Mode</span>}
        </p>
        {/* Hidden rather than removed while the screen has focus: the toolbar
            keeps its layout, so the screen and the buttons don't move under
            the pointer between pressing and letting go. */}
        {live && <span className="remote-hint" data-hidden={focused || undefined}>Click the screen to use the keyboard on it.</span>}
        <span className="remote-actions">
          {choices.length > 1 && (
            <select aria-label="Display" value={snapshot.activeDisplayId ?? ""} disabled={!live} onChange={(event) => session.selectDisplay(Number(event.target.value))}>
              {[...new Set(choices.map((choice) => choice.group))].map((group) => (
                <optgroup key={group} label={group}>
                  {choices.filter((choice) => choice.group === group).map((choice) => <option key={choice.id} value={choice.id}>{choice.label}</option>)}
                </optgroup>
              ))}
            </select>
          )}
          <select aria-label="Quality" value={settings.quality} disabled={!active} onChange={(event) => session.setQuality(event.target.value as QualityPreset)}>
            {QUALITY_ORDER.map((quality) => <option key={quality} value={quality}>{QUALITY_LABELS[quality]}</option>)}
          </select>
          {snapshot.platform === "windows" && (
            <button type="button" className="secondary-button" disabled={!live} onClick={() => session.sendSecureAttention()} title="Send Ctrl+Alt+Del, for the sign-in screen or the security options">Ctrl+Alt+Del</button>
          )}
          <TypeTextMenu session={session} typing={snapshot.typing} disabled={!live} />
          {snapshot.bootstrap && <SettingsMenu session={session} snapshot={snapshot} bootstrap={snapshot.bootstrap} />}
          <button type="button" className="secondary-button" disabled={!live} onClick={() => void fullScreen()} title="Full screen; press and hold Esc to leave it"><Maximize size={15} aria-hidden="true" /><span className="action-label">Full screen</span></button>
          {active && <button type="button" className="danger-button" onClick={() => session.end()}><Unplug size={15} aria-hidden="true" />Disconnect</button>}
        </span>
      </div>
      {snapshot.notice && (
        <p className="form-error remote-notice" role="alert">
          {snapshot.notice}
          <button type="button" className="secondary-button" onClick={() => session.dismissNotice()}>Dismiss</button>
        </p>
      )}
      <div className="remote-stage" ref={stage} data-state={status.state}>
        <canvas
          ref={attach}
          className="remote-screen"
          tabIndex={0}
          style={{ cursor: live ? CURSORS[snapshot.cursor] : "default" }}
          aria-label={`${agent.name}’s screen. Click it to control the device with the mouse and keyboard.`}
          onFocus={() => setFocused(true)}
          onBlur={() => setFocused(false)}
        />
        {!live && <StatusOverlay session={session} status={status} agent={agent} onConnectAgain={onConnectAgain} />}
      </div>
    </div>
  );
}

const seconds = (ms: number) => Math.max(0, Math.ceil(ms / 1_000));

function duration(ms: number) {
  const total = Math.max(0, Math.floor(ms / 1_000));
  return total < 60 ? `${total} s` : `${Math.floor(total / 60)} min ${total % 60} s`;
}

// What the session is doing while there is no video to control.
function StatusOverlay({ session, status, agent, onConnectAgain }: { session: RemoteSession; status: SessionStatus; agent: Agent; onConnectAgain: () => void }) {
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
            <span>If no one answers, the device accepts in {seconds(status.remainingSeconds * 1_000 - (now - status.receivedAt))} s.</span>
          </div>
        </div>
      );
    case "reconnecting":
      return (
        <div className="remote-overlay">
          <div>
            <LoaderCircle size={22} className="spin" aria-hidden="true" />
            {/* The server says when the device is offline before the session can. */}
            <strong>{agent.connected ? status.title : RECONNECT_TITLES.device_unavailable}</strong>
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

function EndedOverlay({ status, agent, onConnectAgain }: { status: Extract<SessionStatus, { state: "ended" }>; agent: Agent; onConnectAgain: () => void }) {
  const { authorizedFetch, can } = useWorkspace();
  const [closing, setClosing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const busy = status.code === "session_in_progress" && (can("sessions.connect") || can("sessions.close_any"));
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
        {!agent.connected && <span>The device is offline.</span>}
      </div>
    </div>
  );
}

// Has the device type text, as if on its keyboard: the browser viewer has
// no shared clipboard.
function TypeTextMenu({ session, typing, disabled }: { session: RemoteSession; typing: boolean; disabled: boolean }) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const [text, setText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const problem = text ? typedTextProblem(text) : null;
  const canRead = typeof navigator !== "undefined" && typeof navigator.clipboard?.readText === "function";

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (problem || !text) return;
    if (session.typeText(text)) {
      setText("");
      close();
    }
  };
  const paste = async () => {
    try {
      setText(await navigator.clipboard.readText());
      setError(null);
    } catch {
      setError("The browser didn’t allow reading the clipboard. Paste into the box instead.");
    }
  };

  return (
    <>
      {typing && <button type="button" className="secondary-button" onClick={() => session.stopTyping()}><Square size={15} aria-hidden="true" />Stop typing</button>}
      <div className="popover-anchor" ref={container}>
        <button ref={trigger} type="button" className="secondary-button" disabled={disabled} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "remote-type-text" : undefined}>
          <Keyboard size={15} aria-hidden="true" /><span className="action-label">Type text</span>
        </button>
        {open && (
          <form id="remote-type-text" className="popover remote-popover" onSubmit={submit}>
            <label htmlFor="remote-type-text-input">Text to type on the device
              <textarea id="remote-type-text-input" rows={4} value={text} onChange={(event) => setText(event.target.value)} aria-invalid={problem !== null} />
            </label>
            <p className="meta-text">The device types it into whatever has focus there, up to {MAX_TYPED_TEXT_CHARS.toLocaleString()} characters.</p>
            {(problem ?? error) && <p className="dialog-error" role="alert">{problem ?? error}</p>}
            <div className="dialog-actions">
              {canRead && <button type="button" className="secondary-button" onClick={() => void paste()}><ClipboardPaste size={15} aria-hidden="true" />Paste clipboard</button>}
              <button className="primary-button" disabled={!text || problem !== null}><Keyboard size={15} aria-hidden="true" />Type</button>
            </div>
          </form>
        )}
      </div>
    </>
  );
}

const CLOSE_ACTIONS: Record<SessionCloseAction, string> = {
  no_action: "Leave the device as it is",
  lock: "Lock the device",
  logout: "Sign its user out",
};

// The session's settings, each as the company allows.
function SettingsMenu({ session, snapshot, bootstrap }: { session: RemoteSession; snapshot: SessionSnapshot; bootstrap: SessionBootstrap }) {
  const { open, setOpen, container, trigger } = usePopover();
  const { settings } = snapshot;
  const idle = bootstrap.idle_disconnect;
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className="secondary-button" onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? "remote-settings" : undefined}>
        <Settings2 size={15} aria-hidden="true" /><span className="action-label">Settings</span>
      </button>
      {open && (
        <div id="remote-settings" className="popover remote-popover remote-settings" role="group" aria-label="Session settings">
          <label>Disconnect when I’m idle for
            <select value={snapshot.idleMinutes ?? "never"} disabled={!idle.allow_override} onChange={(event) => session.setIdleMinutes(event.target.value === "never" ? null : Number(event.target.value))}>
              <option value="never">{idleLabel(null)}</option>
              {IDLE_DISCONNECT_MINUTES.map((minutes) => <option key={minutes} value={minutes}>{idleLabel(minutes)}</option>)}
            </select>
          </label>
          <label>When the session ends
            <select value={settings.closeAction} onChange={(event) => session.setCloseAction(event.target.value as SessionCloseAction)}>
              {(Object.keys(CLOSE_ACTIONS) as SessionCloseAction[]).map((action) => <option key={action} value={action}>{CLOSE_ACTIONS[action]}</option>)}
            </select>
          </label>
          <label className="remote-check">
            <input type="checkbox" checked={effective(bootstrap.idle_policy, settings.preventIdleLock)} disabled={!bootstrap.idle_policy.allow_override} onChange={(event) => session.setPreventIdleLock(event.target.checked)} />
            Keep the device from locking or sleeping
          </label>
          <label className="remote-check">
            <input type="checkbox" checked={effective(bootstrap.clear_clipboard_policy, settings.clearClipboard)} disabled={!bootstrap.clear_clipboard_policy.allow_override} onChange={(event) => session.setClearClipboard(event.target.checked)} />
            Empty its clipboard when the session ends
          </label>
          <label className="remote-check">
            <input type="checkbox" checked={settings.remoteCursor} onChange={(event) => session.setRemoteCursor(event.target.checked)} />
            Show the device’s pointer in the video
          </label>
          <label className="remote-check">
            <input type="checkbox" checked={settings.wallpaperHidden} onChange={(event) => session.setWallpaperHidden(event.target.checked)} />
            Hide the wallpaper
          </label>
          {snapshot.platform !== "linux" && (
            <label className="remote-check">
              <input type="checkbox" checked={settings.displayBorder ?? bootstrap.display_border} onChange={(event) => session.setDisplayBorder(event.target.checked)} />
              Show a border around the screen you’re viewing
            </label>
          )}
          {(!idle.allow_override || !bootstrap.idle_policy.allow_override || !bootstrap.clear_clipboard_policy.allow_override) && (
            <p className="meta-text">Your company sets the settings you can’t change.</p>
          )}
        </div>
      )}
    </div>
  );
}
