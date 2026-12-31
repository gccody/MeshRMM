// The session toolbar's menus, as the native viewer's (remote/src/toolbar):
// the display and quality, the remote computer's credentials and power,
// typing text, files and the toolbox, and the gear menu's settings.
import {
  Check,
  ChevronDown,
  ClipboardPaste,
  FileDown,
  FileUp,
  Folder,
  FolderUp,
  Gauge,
  KeyRound,
  Keyboard,
  Monitor,
  Power,
  RefreshCw,
  Settings2,
  Square,
  Wrench,
} from "lucide-react";
import { type FormEvent, Fragment, type ReactNode, useEffect, useRef, useState } from "react";
import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { ModalDialog } from "../../lib/modal-dialog";
import { usePopover } from "../../lib/use-popover";
import { fromFileList } from "../files/picked";
import { formatBytes } from "../toolbox/model";
import { supportsChroma } from "./codec";
import {
  IDLE_DISCONNECT_MINUTES,
  MAX_TYPED_TEXT_CHARS,
  BANDWIDTH_LIMITS,
  QUALITY_LABELS,
  QUALITY_ORDER,
  bandwidthLimitLabel,
  clipboardSyncLabel,
  DENIED,
  type SessionBootstrap,
  displayChoices,
  effective,
  idleLabel,
  typedTextProblem,
} from "./model";
import type { DevicePlatform, HeadlessResolution, SessionCloseAction } from "./protocol";
import { type RemoteSession, SHORTCUT_KEYS, type SessionSnapshot, type ShortcutKey, type ViewerShortcut } from "./session";
import type { SessionFile, SessionScript } from "./session-tools";

// A toolbar button that opens a menu; `children` gets the function that
// closes it, for an item to call when chosen.
function MenuButton({ id, icon, label, text, disabled = false, active = false, badge, onOpen, className = "", children }: {
  id: string;
  icon: ReactNode;
  // The accessible name, also its tooltip.
  label: string;
  text?: string;
  disabled?: boolean;
  active?: boolean;
  badge?: ReactNode;
  onOpen?: () => void;
  className?: string;
  children: (close: () => void) => ReactNode;
}) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const shown = open && !disabled;
  return (
    <div className="popover-anchor" ref={container}>
      <button
        ref={trigger}
        type="button"
        className="remote-tool"
        title={label}
        aria-label={label}
        disabled={disabled}
        data-active={active || undefined}
        aria-expanded={shown}
        aria-controls={shown ? id : undefined}
        onClick={() => {
          if (!open) onOpen?.();
          setOpen(!open);
        }}
      >
        {icon}
        {text && <span className="remote-tool-text">{text}</span>}
        <ChevronDown size={12} className="remote-tool-chevron" aria-hidden="true" />
        {badge}
      </button>
      {shown && <div id={id} className={`popover menu remote-menu ${className}`}>{children(close)}</div>}
    </div>
  );
}

// A menu item that shows whether it is the one chosen.
function Choice({ chosen, disabled, title, onChoose, children }: { chosen: boolean; disabled?: boolean; title?: string; onChoose: () => void; children: ReactNode }) {
  return (
    <button type="button" aria-pressed={chosen} disabled={disabled} title={title} onClick={onChoose}>
      <Check size={15} className={chosen ? undefined : "invisible"} aria-hidden="true" />
      {children}
    </button>
  );
}

const Status = ({ children }: { children: ReactNode }) => <p className="remote-menu-status">{children}</p>;

// "1" for "Display 1 (main)", and the first word of other labels, as the
// native toolbar shows the display it's on.
function shortDisplayLabel(label: string) {
  const number = /^Display (\d+)/u.exec(label);
  return number ? number[1] : label.split(" ")[0];
}

// The device's displays, each desktop session's together; ➤ marks the one
// with the device's own pointer.
export function DisplayMenu({ session, snapshot, live }: { session: RemoteSession; snapshot: SessionSnapshot; live: boolean }) {
  const choices = displayChoices(snapshot.displays);
  if (choices.length < 2) return null;
  const current = choices.find((choice) => choice.id === snapshot.activeDisplayId);
  const groups = [...new Set(choices.map((choice) => choice.group))];
  const shortcut = snapshot.settings.shortcuts.nextDisplay;
  return (
    <MenuButton
      id="remote-displays"
      icon={<Monitor size={15} aria-hidden="true" />}
      label={`Display: ${current ? (groups.length > 1 ? `${current.group}, ${current.label}` : current.label) : "none"}${shortcut === "Off" ? "" : ` (${shortcut} shows the next)`}`}
      text={current ? shortDisplayLabel(current.label) : undefined}
      disabled={!live}
    >
      {(close) =>
        groups.map((group, index) => (
          <Fragment key={group}>
            {index > 0 && <hr />}
            {groups.length > 1 && <p className="menu-label">{group}</p>}
            {choices
              .filter((choice) => choice.group === group)
              .map((choice) => (
                <Choice key={choice.id} chosen={choice.id === snapshot.activeDisplayId} onChoose={() => { close(); session.selectDisplay(choice.id); }}>
                  {choice.id === snapshot.agentPointerDisplay && <span title="The device’s pointer is on this display">➤ </span>}
                  {choice.label}
                </Choice>
              ))}
          </Fragment>
        ))
      }
    </MenuButton>
  );
}

export function QualityMenu({ session, snapshot, active }: { session: RemoteSession; snapshot: SessionSnapshot; active: boolean }) {
  const { quality, chroma } = snapshot.settings;
  const crisp = supportsChroma(snapshot.profiles, "Yuv444");
  const limit = quality.bandwidth_limit_bits_per_second;
  return (
    <MenuButton
      id="remote-quality"
      icon={<Gauge size={15} aria-hidden="true" />}
      label={`Quality: ${QUALITY_LABELS[quality.preset]}${limit === null ? "" : `, up to ${bandwidthLimitLabel(limit)}`}${chroma === "Yuv444" && crisp ? ", 4:4:4 color" : ""}`}
      disabled={!active}
    >
      {(close) => (
        <>
          {QUALITY_ORDER.map((preset) => (
            <Choice key={preset} chosen={preset === quality.preset} onChoose={() => { close(); session.setQuality(preset); }}>{QUALITY_LABELS[preset]}</Choice>
          ))}
          <hr />
          {BANDWIDTH_LIMITS.map((choice) => (
            <Choice key={choice ?? "none"} chosen={choice === limit} onChoose={() => { close(); session.setBandwidthLimit(choice); }}>
              {choice === null ? "No bandwidth limit" : `Limit to ${bandwidthLimitLabel(choice)}`}
            </Choice>
          ))}
          <hr />
          <Choice chosen={chroma === "Yuv420" || !crisp} onChoose={() => { close(); session.setChroma("Yuv420"); }}>4:2:0 efficient color</Choice>
          <Choice chosen={chroma === "Yuv444" && crisp} disabled={!crisp} title={crisp ? "Sharper text and lines, for more bandwidth" : "This browser can’t decode 4:4:4 video"} onChoose={() => { close(); session.setChroma("Yuv444"); }}>
            4:4:4 crisp color
          </Choice>
        </>
      )}
    </MenuButton>
  );
}

// When stored credentials can be filled on `platform`.
function promptHint(platform: DevicePlatform | null) {
  switch (platform) {
    case "macos":
      return "Available while the login window, the lock screen or an authorization dialog asks for a password";
    case "linux":
      return "Available while a login screen, a lock screen or a polkit dialog other than GNOME’s asks for a password";
    default:
      return "Available while a Windows sign-in or UAC prompt shows";
  }
}

const NO_CREDENTIALS = { available: false, saved: false, prompt_active: false, can_autofill: false, prompt_ready: false, message: "" };

// The device's own saved credentials (autofill), then the credentials the
// website keeps for the device, each filled while a sign-in prompt shows
// there.
export function CredentialsMenu({ session, snapshot, live }: { session: RemoteSession; snapshot: SessionSnapshot; live: boolean }) {
  const credentials = snapshot.credentials ?? NO_CREDENTIALS;
  const { tools } = snapshot;
  const allowed = !snapshot.viewOnly;
  const listing = tools.credentials;
  const offered = listing !== null && listing.unavailable === null && listing.credentials.length > 0;
  const fillable = credentials.can_autofill || (credentials.prompt_ready && offered);
  const message = [credentials.message, tools.fillStatus].filter((part) => part !== "").join(" · ");
  // A prompt that shows is worth knowing what can fill it.
  const promptReady = credentials.prompt_ready;
  useEffect(() => {
    if (promptReady) void session.tools.refreshCredentials();
  }, [promptReady, session]);
  return (
    <MenuButton
      id="remote-credentials"
      icon={<KeyRound size={15} aria-hidden="true" />}
      label={message ? `Credentials: ${message}` : "Credentials"}
      disabled={!allowed || !live}
      active={credentials.prompt_active}
      badge={fillable ? <i className="remote-tool-badge" aria-hidden="true" /> : null}
      onOpen={() => void session.tools.refreshCredentials()}
    >
      {(close) => (
        <>
          <button type="button" disabled={!credentials.can_autofill} onClick={() => { close(); session.autofillCredentials(); }}>Autofill saved credentials</button>
          <button type="button" disabled={!credentials.available || credentials.prompt_active} onClick={() => { close(); session.promptForCredentials(); }}>Prompt for credentials</button>
          <button type="button" disabled={!credentials.saved || credentials.prompt_active} onClick={() => { close(); session.forgetCredentials(); }}>Forget saved credentials</button>
          <hr />
          {listing === null ? (
            <Status>{tools.credentialsLoading || !tools.credentialsError ? "Loading stored credentials…" : `Stored credentials could not be loaded: ${tools.credentialsError}`}</Status>
          ) : listing.unavailable !== null ? (
            <Status>{listing.unavailable}</Status>
          ) : listing.credentials.length === 0 ? (
            <Status>No stored credentials for this device. Add them in the website.</Status>
          ) : (
            <>
              <p className="menu-label">Fill a stored credential</p>
              {listing.credentials.map((credential) => (
                <button key={credential.id} type="button" disabled={!credentials.prompt_ready || tools.filling} onClick={() => { close(); session.tools.fill(credential); }}>
                  {credential.name} ({credential.username})
                </button>
              ))}
              {!credentials.prompt_ready && <Status>{promptHint(snapshot.platform)}</Status>}
            </>
          )}
          {tools.fillStatus && <Status>{tools.fillStatus}</Status>}
        </>
      )}
    </MenuButton>
  );
}

// What the viewer asks before restarting the device.
const RESTART_CONFIRMATIONS = {
  normal: {
    title: "Restart the remote computer?",
    text: "The remote computer restarts now, closing applications without saving. The session reconnects once the agent is back online.",
    confirm: "Restart",
  },
  safeMode: {
    title: "Restart the remote computer in Safe Mode?",
    text: "Windows restarts now in Safe Mode with Networking, closing applications without saving. The session reconnects once the agent is back online. The restart after that returns Windows to normal mode.",
    confirm: "Restart in Safe Mode",
  },
};

export function ConfirmDialog({ id, title, text, confirm, onConfirm, onCancel }: { id: string; title: string; text: string; confirm: string; onConfirm: () => void; onCancel: () => void }) {
  return (
    <ModalDialog className="dialog" labelledBy={`${id}-title`} onClose={onCancel}>
      <h2 id={`${id}-title`}>{title}</h2>
      <p>{text}</p>
      <div className="dialog-actions">
        <button type="button" className="secondary-button" onClick={onCancel}>Cancel</button>
        <button type="button" className="danger-button" onClick={onConfirm}>{confirm}</button>
      </div>
    </ModalDialog>
  );
}

// Restarting the device, normally or, on Windows, in Safe Mode. Turning off
// one's own keyboard and mouse leaves this.
export function PowerMenu({ session, snapshot, live }: { session: RemoteSession; snapshot: SessionSnapshot; live: boolean }) {
  const [confirming, setConfirming] = useState<keyof typeof RESTART_CONFIRMATIONS | null>(null);
  const { platform, safeMode } = snapshot;
  // The device says what it is once its Agent connects.
  const known = platform !== null && live;
  const label = !known
    ? "Restart is unavailable until the agent connects"
    : safeMode
      ? "Restart the remote computer, which is in Safe Mode"
      : platform === "macos"
        ? "Restart the remote Mac"
        : "Restart the remote computer";
  const confirmation = confirming && RESTART_CONFIRMATIONS[confirming];
  return (
    <>
      <MenuButton id="remote-power" icon={<Power size={15} aria-hidden="true" />} label={label} text={safeMode ? "Safe Mode" : undefined} disabled={!known}>
        {(close) => (
          <>
            {safeMode && (
              <>
                <Status>Windows is in Safe Mode</Status>
                <hr />
              </>
            )}
            <button type="button" onClick={() => { close(); setConfirming("normal"); }}>{safeMode ? "Restart normally…" : "Restart…"}</button>
            {platform === "windows" && <button type="button" onClick={() => { close(); setConfirming("safeMode"); }}>Restart in Safe Mode with Networking…</button>}
          </>
        )}
      </MenuButton>
      {confirmation && (
        <ConfirmDialog
          id="remote-restart"
          {...confirmation}
          onCancel={() => setConfirming(null)}
          onConfirm={() => {
            session.restart(confirming === "safeMode");
            setConfirming(null);
          }}
        />
      )}
    </>
  );
}

// Has the device type text, as if on its keyboard: for fields that don't
// take a paste, such as a sign-in screen's.
// `denied` says why the session may not.
export function TypeTextMenu({ session, typing, disabled, denied }: { session: RemoteSession; typing: boolean; disabled: boolean; denied: string | null }) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const [text, setText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const problem = text ? typedTextProblem(text) : null;
  const canRead = typeof navigator !== "undefined" && typeof navigator.clipboard?.readText === "function";
  const off = disabled || denied !== null;
  const shown = open && !off;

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
      {typing && (
        <button type="button" className="remote-tool" data-active title="Stop typing the text" aria-label="Stop typing the text" onClick={() => session.stopTyping()}>
          <Square size={15} aria-hidden="true" />
        </button>
      )}
      <div className="popover-anchor" ref={container}>
        <button
          ref={trigger}
          type="button"
          className="remote-tool"
          title={denied ?? "Type text on the device"}
          aria-label={denied ? `Type text on the device: ${denied}` : "Type text on the device"}
          disabled={off}
          onClick={() => setOpen(!open)}
          aria-expanded={shown}
          aria-controls={shown ? "remote-type-text" : undefined}
        >
          <Keyboard size={15} aria-hidden="true" />
        </button>
        {shown && (
          <form id="remote-type-text" className="popover remote-popover" onSubmit={submit}>
            <label htmlFor="remote-type-text-input">Text to type on the device
              <textarea id="remote-type-text-input" {...NOT_A_LOGIN_FIELD} rows={4} value={text} onChange={(event) => setText(event.target.value)} aria-invalid={problem !== null} />
            </label>
            <p className="meta-text">The device types it into whatever has focus there, up to {MAX_TYPED_TEXT_CHARS.toLocaleString()} characters. To paste, use the paste keys on the screen instead.</p>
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

// Sending files and folders to the device's Documents, and asking the
// device for files, which its user picks.
export function FilesMenu({ session, snapshot, live }: { session: RemoteSession; snapshot: SessionSnapshot; live: boolean }) {
  const { transfers, grant } = snapshot;
  const allowed = grant.files_to_device || grant.files_from_device;
  const filesInput = useRef<HTMLInputElement>(null);
  const folderInput = useRef<HTMLInputElement>(null);
  const send = (list: FileList | null) => {
    const picked = fromFileList(list);
    if (picked.files.length) session.sendFiles(picked);
  };
  const ready = live && transfers.available;
  return (
    <>
      <input ref={filesInput} type="file" multiple hidden onChange={(event) => { send(event.target.files); event.target.value = ""; }} />
      <input ref={folderInput} type="file" hidden {...{ webkitdirectory: "" }} onChange={(event) => { send(event.target.files); event.target.value = ""; }} />
      <MenuButton
        id="remote-files"
        icon={<Folder size={15} aria-hidden="true" />}
        label={!allowed ? "Your role doesn’t let you send or receive files in this session" : transfers.status ? `Files: ${transfers.status}` : "Send or receive files"}
        disabled={!live || !allowed}
        active={transfers.sending !== null || transfers.receiving !== null || transfers.awaitingPick}
      >
        {(close) => (
          <>
            <button type="button" disabled={!ready || !grant.files_to_device} onClick={() => { close(); filesInput.current?.click(); }}><FileUp size={15} aria-hidden="true" />Send files…</button>
            <button type="button" disabled={!ready || !grant.files_to_device} onClick={() => { close(); folderInput.current?.click(); }}><FolderUp size={15} aria-hidden="true" />Send a folder…</button>
            <button type="button" disabled={!ready || !grant.files_from_device} onClick={() => { close(); void session.receiveFiles(); }}><FileDown size={15} aria-hidden="true" />Receive files…</button>
            {transfers.sending && <button type="button" onClick={() => { close(); session.stopSending(); }}><Square size={15} aria-hidden="true" />Stop sending</button>}
            {!transfers.available && live && <Status>Waiting for file-transfer support…</Status>}
            {transfers.status && (
              <>
                <hr />
                <Status>{transfers.status}</Status>
              </>
            )}
            {!grant.files_to_device && <Status>{DENIED.files_to_device}.</Status>}
            {!grant.files_from_device && <Status>{DENIED.files_from_device}.</Status>}
            {grant.files_to_device && <Status>Files you send go to the Documents folder{grant.control ? <>; you can also drop them on the screen{grant.clipboard_to_device ? ", or paste them there" : ""}</> : ""}.</Status>}
          </>
        )}
      </MenuButton>
    </>
  );
}

// Items grouped by their folder, the top level first.
function byFolder<T extends { folder: string; name: string }>(items: readonly T[]): [string, T[]][] {
  const folders = new Map<string, T[]>();
  for (const item of [...items].sort((a, b) => a.folder.localeCompare(b.folder) || a.name.localeCompare(b.name))) {
    const list = folders.get(item.folder) ?? [];
    list.push(item);
    folders.set(item.folder, list);
  }
  return [...folders];
}

function FolderHeading({ folder }: { folder: string }) {
  return folder ? <p className="remote-menu-folder"><Folder size={13} aria-hidden="true" />{folder.split("/").join(" › ")}</p> : null;
}

// The technician's scripts, to run as the signed-in user or the system
// account, and library files, to send to Documents. The website keeps each
// run's result.
export function ToolboxMenu({ session, snapshot, live }: { session: RemoteSession; snapshot: SessionSnapshot; live: boolean }) {
  const { tools } = snapshot;
  const listing = tools.listing;
  // Files sent to the background desktop go to Public Documents, which it
  // shows as its own.
  const background = snapshot.displays.find((display) => display.id === snapshot.activeDisplayId)?.session === "Background";
  const run = (close: () => void, script: SessionScript, runAs: "user" | "system") => {
    close();
    session.tools.runScript(script, runAs);
  };
  const sendFile = (close: () => void, file: SessionFile) => {
    close();
    session.tools.sendFile(file, background);
  };
  return (
    <MenuButton
      id="remote-toolbox"
      icon={<Wrench size={15} aria-hidden="true" />}
      label={!live ? "The toolbox is unavailable until the session connects" : tools.status ? `Toolbox: ${tools.status}` : "Toolbox: run scripts and send files"}
      disabled={!live}
      active={tools.busy > 0}
      onOpen={() => void session.tools.refresh()}
      className="remote-toolbox-menu"
    >
      {(close) => (
        <>
          {listing === null ? (
            <Status>{tools.loading || !tools.error ? "Loading the toolbox…" : `The toolbox could not be loaded: ${tools.error}`}</Status>
          ) : (
            <>
              <p className="menu-label">Run a script</p>
              {listing.scripts.length === 0 && <Status>No scripts you can run on this device.</Status>}
              {byFolder(listing.scripts).map(([folder, scripts]) => (
                <Fragment key={folder}>
                  <FolderHeading folder={folder} />
                  {scripts.map((script) => (
                    <div key={script.id} className="remote-menu-row">
                      <span title={script.description || undefined}>{script.name}</span>
                      <button type="button" className="remote-menu-small" title={`Run ${script.name} as the signed-in user`} aria-label={`Run ${script.name} as the signed-in user`} onClick={() => run(close, script, "user")}>User</button>
                      <button type="button" className="remote-menu-small" title={`Run ${script.name} as the system account`} aria-label={`Run ${script.name} as the system account`} onClick={() => run(close, script, "system")}>System</button>
                    </div>
                  ))}
                </Fragment>
              ))}
              <hr />
              <p className="menu-label">Send a file to {background ? "Public Documents" : "Documents"}</p>
              {listing.files.length === 0 && <Status>No library files you can send.</Status>}
              {byFolder(listing.files).map(([folder, files]) => (
                <Fragment key={folder}>
                  <FolderHeading folder={folder} />
                  {files.map((file) => (
                    <button key={file.id} type="button" onClick={() => sendFile(close, file)}>
                      <FileUp size={15} aria-hidden="true" />
                      <span className="remote-menu-name">{file.name}</span>
                      <span className="menu-trailing remote-menu-size">{formatBytes(file.size_bytes)}</span>
                    </button>
                  ))}
                </Fragment>
              ))}
            </>
          )}
          <hr />
          <button type="button" disabled={tools.loading} onClick={() => void session.tools.refresh(true)}><RefreshCw size={15} aria-hidden="true" />Refresh the toolbox</button>
          {tools.status && <Status>{tools.status}</Status>}
        </>
      )}
    </MenuButton>
  );
}

const CLOSE_ACTIONS: Record<SessionCloseAction, string> = {
  no_action: "Leave its user signed in",
  lock: "Lock the device",
  logout: "Sign its user out",
};

const HEADLESS_PRESETS: readonly HeadlessResolution[] = [
  { width: 1280, height: 720 },
  { width: 1366, height: 768 },
  { width: 1600, height: 900 },
  { width: 1920, height: 1080 },
  { width: 2560, height: 1440 },
  { width: 3840, height: 2160 },
];

const resolutionKey = (resolution: HeadlessResolution) => `${resolution.width}x${resolution.height}`;
const shortcutLabel = (key: ShortcutKey) => (key === "Off" ? "Off (send the key to the device)" : key);

function Toggle({ checked, disabled, onChange, children, title }: { checked: boolean; disabled?: boolean; onChange: (checked: boolean) => void; children: ReactNode; title?: string }) {
  return (
    <label className="remote-check" title={title}>
      <input type="checkbox" checked={checked} disabled={disabled} onChange={(event) => onChange(event.target.checked)} />
      {children}
    </label>
  );
}

// The gear menu: the session's, the remote computer's and this viewer's
// settings, and what happens when the session ends, each as the company
// allows.
export function SettingsMenu({ session, snapshot, bootstrap }: { session: RemoteSession; snapshot: SessionSnapshot; bootstrap: SessionBootstrap }) {
  const { open, setOpen, container, trigger } = usePopover();
  const { settings, maintenance, platform, grant } = snapshot;
  // Why what acts on the device is off.
  const denied = grant.control ? undefined : `${DENIED.control}.`;
  const clipboard = grant.clipboard_to_device || grant.clipboard_from_device;
  const idle = bootstrap.idle_disconnect;
  const managed = !idle.allow_override || !bootstrap.idle_policy.allow_override || !bootstrap.clear_clipboard_policy.allow_override;
  const headless = HEADLESS_PRESETS.some((preset) => resolutionKey(preset) === resolutionKey(settings.headless))
    ? HEADLESS_PRESETS
    : [...HEADLESS_PRESETS, settings.headless];
  const live = snapshot.status.state === "streaming";
  return (
    <div className="popover-anchor" ref={container}>
      <button
        ref={trigger}
        type="button"
        className="remote-tool"
        title="Session settings"
        aria-label="Session settings"
        onClick={() => setOpen(!open)}
        aria-expanded={open}
        aria-controls={open ? "remote-settings" : undefined}
      >
        <Settings2 size={15} aria-hidden="true" />
      </button>
      {open && (
        <div id="remote-settings" className="popover remote-popover remote-settings" role="group" aria-label="Session settings">
          <p className="menu-label">Session</p>
          <button type="button" className="secondary-button" disabled={!live && !snapshot.recording.active} onClick={() => void session.toggleRecording()}>
            {snapshot.recording.active ? "Stop recording and download it" : "Record the video"}
          </button>
          <Toggle
            checked={snapshot.audio}
            disabled={snapshot.audioFormats.length === 0}
            title={snapshot.audioFormats.length === 0 ? "This browser can’t play the device’s sound" : undefined}
            onChange={(on) => session.setAudio(on)}
          >
            Play the device’s sound
          </Toggle>
          <Toggle checked={snapshot.viewOnly || !grant.control} disabled={!grant.control} title={denied ?? "Stop sending your keyboard and mouse to the remote computer."} onChange={(on) => session.setViewOnly(on)}>View only</Toggle>
          <Toggle checked={settings.syncClipboard && clipboard} disabled={!clipboard} title={clipboard ? "Copy on one computer, paste on the other. The browser may ask first." : undefined} onChange={(on) => session.setClipboardSync(on)}>{clipboardSyncLabel(grant)}</Toggle>
          <label>Disconnect when I’m idle for
            <select value={snapshot.idleMinutes ?? "never"} disabled={!idle.allow_override} onChange={(event) => session.setIdleMinutes(event.target.value === "never" ? null : Number(event.target.value))}>
              <option value="never">{idleLabel(null)}</option>
              {IDLE_DISCONNECT_MINUTES.map((minutes) => <option key={minutes} value={minutes}>{idleLabel(minutes)}</option>)}
            </select>
          </label>

          <hr />
          <p className="menu-label">Remote computer</p>
          <Toggle
            checked={maintenance.inputBlocked}
            disabled={!grant.control || !maintenance.available || maintenance.blackedOut}
            title={denied ?? "Only your keyboard and mouse work on the device."}
            onChange={(on) => session.setAgentInputBlocked(on)}
          >
            Block the user’s keyboard and mouse
          </Toggle>
          {platform !== "linux" && (
            <Toggle
              checked={maintenance.blackedOut}
              disabled={!grant.control || !maintenance.available}
              title={denied ?? "The device’s screens go black for anyone there, and its keyboard and mouse stop working; you still see them."}
              onChange={(on) => session.setBlackout(on)}
            >
              Black out the screens
            </Toggle>
          )}
          <Toggle
            checked={effective(bootstrap.idle_policy, settings.preventIdleLock)}
            disabled={!bootstrap.idle_policy.allow_override}
            onChange={(on) => session.setPreventIdleLock(on)}
          >
            Keep the device from locking or sleeping
          </Toggle>
          {platform !== "linux" && (
            <Toggle checked={settings.displayBorder ?? bootstrap.display_border} onChange={(on) => session.setDisplayBorder(on)}>
              Highlight the monitor I’m viewing
            </Toggle>
          )}
          <Toggle checked={settings.wallpaperHidden && grant.control} disabled={!grant.control} title={denied} onChange={(on) => session.setWallpaperHidden(on)}>Hide the wallpaper</Toggle>
          <label>Size without a monitor
            <select
              value={resolutionKey(settings.headless)}
              onChange={(event) => {
                const chosen = headless.find((preset) => resolutionKey(preset) === event.target.value);
                if (chosen) session.setHeadlessResolution(chosen);
              }}
            >
              {headless.map((preset) => <option key={resolutionKey(preset)} value={resolutionKey(preset)}>{preset.width} × {preset.height}</option>)}
            </select>
          </label>

          <hr />
          <p className="menu-label">This viewer</p>
          <Toggle checked={settings.remoteCursor} onChange={(on) => session.setRemoteCursor(on)}>Show the device’s pointer in the video</Toggle>
          {([["nextDisplay", "Next display key"], ["diagnostics", "Diagnostics key"]] as [ViewerShortcut, string][]).map(([shortcut, title]) => (
            <label key={shortcut}>{title}
              <select value={settings.shortcuts[shortcut]} onChange={(event) => session.setShortcut(shortcut, event.target.value as ShortcutKey)}>
                {SHORTCUT_KEYS.map((key) => <option key={key} value={key}>{shortcutLabel(key)}</option>)}
              </select>
            </label>
          ))}

          <hr />
          <p className="menu-label">When the session ends</p>
          <Toggle checked={settings.confirmDisconnect} onChange={(on) => session.setConfirmDisconnect(on)}>Ask before disconnecting</Toggle>
          <Toggle
            checked={effective(bootstrap.clear_clipboard_policy, grant.control ? settings.clearClipboard : null)}
            disabled={!grant.control || !bootstrap.clear_clipboard_policy.allow_override}
            title={denied}
            onChange={(on) => session.setClearClipboard(on)}
          >
            Empty the device’s clipboard
          </Toggle>
          <label>Then
            <select value={grant.control ? settings.closeAction : "no_action"} disabled={!grant.control} title={denied} onChange={(event) => session.setCloseAction(event.target.value as SessionCloseAction)}>
              {(Object.keys(CLOSE_ACTIONS) as SessionCloseAction[]).map((action) => <option key={action} value={action}>{CLOSE_ACTIONS[action]}</option>)}
            </select>
          </label>
          {managed && <p className="meta-text">Your company sets the settings you can’t change.</p>}
          {denied && <p className="meta-text">{denied} That leaves out the settings that act on it.</p>}
        </div>
      )}
    </div>
  );
}
