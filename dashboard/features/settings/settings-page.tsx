
import { LoaderCircle, RefreshCw, TriangleAlert } from "lucide-react";
import { type FormEvent, useCallback, useEffect, useRef, useState } from "react";
import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { AuthenticationRequired, RequestError, errorText, expectJson, jsonBody } from "../../lib/http";
import { CategoryPage } from "../workspace/category-tabs";
import { useWorkspace } from "../workspace/workspace-context";
import { AgentRolloutSection } from "./agent-rollout-section";
import {
  DEFAULT_BLACKOUT_MESSAGE,
  DEFAULT_CONNECTION_APPROVAL_MESSAGE,
  DEFAULT_CONNECTION_NOTIFICATION_MESSAGE,
  IDLE_DISCONNECT_MINUTES,
  MAX_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS,
  MAX_CONNECTION_APPROVAL_TIMEOUT_SECONDS,
  MAX_INSTANCE_NAME_LENGTH,
  MIN_CONNECTION_APPROVAL_TIMEOUT_SECONDS,
  SETTINGS_TABS,
  TERMINAL_IDLE_TIMEOUT_MINUTES,
  FILE_TRANSFER_LIMITS_MB,
  formatTransferLimit,
  UPDATE_SCAN_INTERVALS,
  type GeneralSettings,
  type SettingsDraft,
  SETTING_LABELS,
  settingsUpdate,
  formatIdleDisconnect,
  formatScanInterval,
  isBlackoutMessageValid,
  isConnectionApprovalDraftValid,
  isConnectionApprovalLockIdleValid,
  isConnectionApprovalMessageValid,
  isConnectionApprovalTimeoutValid,
  isConnectionNotificationMessageValid,
  isInstanceNameValid,
} from "./general-settings";
import "./settings.css";

// A cleared number field holds NaN in the draft, which the input shows empty.
const numberInputValue = (value: number) => (Number.isNaN(value) ? "" : value);

// The server's name and the remote session policy. The workspace shell
// keeps the loaded settings and the unsaved draft, so edits survive moving
// to another page and back.
export function SettingsPanel() {
  const { account, authorizedFetch, refreshAccount, settings, setSettings, settingsDraft } = useWorkspace();
  const displayName = account.user.display_name;
  const { draft, updateDraft, discardDraft, isDirty, overwrites, settingsTab, setSettingsTab } = settingsDraft;
  const [settingsNotice, setSettingsNotice] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loadAttempt, setLoadAttempt] = useState(0);
  const [isSaving, setIsSaving] = useState(false);

  // Counts saves, so a read begun before one doesn't bring back what it
  // replaced.
  const saves = useRef(0);

  const fetchSettings = useCallback(
    async () => expectJson<GeneralSettings>(await authorizedFetch("/v1/settings"), "The settings could not be loaded."),
    [authorizedFetch],
  );

  // Loads on each visit, as someone else may have changed them since the last
  // one; until then the page shows what the shell kept.
  useEffect(() => {
    let cancelled = false;
    const before = saves.current;
    fetchSettings().then(
      (loaded) => {
        if (!cancelled && saves.current === before) setSettings(loaded);
      },
      (error: unknown) => {
        if (!cancelled && !(error instanceof AuthenticationRequired)) setLoadError(errorText(error, "The settings could not be loaded."));
      },
    );
    return () => {
      cancelled = true;
    };
  }, [fetchSettings, loadAttempt, setSettings]);

  const instanceNameValid = isInstanceNameValid(draft.instanceName);

  const blackoutMessageValid = isBlackoutMessageValid(draft.blackoutMessage);
  const notificationMessageValid = isConnectionNotificationMessageValid(draft.connectionNotificationMessage);
  const approvalValid = isConnectionApprovalDraftValid(draft);

  const saveSettings = async (event: FormEvent) => {
    event.preventDefault();
    if (!settings) return;
    saves.current += 1;
    setIsSaving(true);
    setSettingsNotice(null);
    setSaveError(null);
    try {
      const response = await authorizedFetch("/v1/settings", jsonBody(settingsUpdate(draft, settings), "PATCH"));
      setSettings(await expectJson<GeneralSettings>(response, "The settings could not be saved."));
      setSettingsNotice("Settings saved.");
      // The server's name and idle timeout reach every page through these.
      void refreshAccount().catch(() => {});
    } catch (requestError) {
      if (requestError instanceof RequestError && requestError.code === "settings_changed") {
        // The newer settings go under the edits, which stay, and the page
        // names those someone else changed too.
        await fetchSettings().then(setSettings, () => {});
      }
      if (!(requestError instanceof AuthenticationRequired)) {
        setSaveError(errorText(requestError, "The settings could not be saved."));
      }
    } finally {
      setIsSaving(false);
    }
  };

  return (
    <CategoryPage label="Settings categories" idPrefix="settings" tabs={SETTINGS_TABS} selected={settingsTab} onSelect={setSettingsTab}>
      {!settings ? (
        loadError
          ? <div className="management-panel account-status"><p role="alert">{loadError}</p><button type="button" className="secondary-button" onClick={() => { setLoadError(null); setLoadAttempt((attempt) => attempt + 1); }}><RefreshCw size={16} /> Try again</button></div>
          : <p role="status">Loading settings…</p>
      ) : <>
        <form className="company-settings-form" onSubmit={saveSettings}>
          <fieldset disabled={isSaving}>
            <section className="settings-section" id="settings-general" role="tabpanel" aria-labelledby="settings-tab-general" hidden={settingsTab !== "general"} tabIndex={0}>
              <h2>General</h2>
              <p>The name appears here, in emails and in authenticator apps.</p>
              <label htmlFor="instance-name">Server name<input id="instance-name" {...NOT_A_LOGIN_FIELD} required maxLength={MAX_INSTANCE_NAME_LENGTH} value={draft.instanceName} onChange={(event) => updateDraft({ instanceName: event.target.value })} aria-invalid={!instanceNameValid} />
              </label>
              <label htmlFor="idle-timeout">Sign out browsers inactive for<select id="idle-timeout" value={draft.idleTimeoutMinutes} onChange={(event) => updateDraft({ idleTimeoutMinutes: Number(event.target.value) })}>
                <option value={5}>5 minutes</option>
                <option value={15}>15 minutes</option>
                <option value={30}>30 minutes</option>
                <option value={60}>1 hour</option>
                <option value={120}>2 hours</option>
                <option value={240}>4 hours</option>
                <option value={480}>8 hours</option>
                <option value={720}>12 hours</option>
                <option value={1440}>24 hours</option>
              </select>
              </label>
              <label htmlFor="update-scan-interval">Devices look for operating system updates<select id="update-scan-interval" value={draft.updateScanIntervalHours} onChange={(event) => updateDraft({ updateScanIntervalHours: Number(event.target.value) })} aria-describedby="update-scan-interval-help">
                {(UPDATE_SCAN_INTERVALS.includes(draft.updateScanIntervalHours as (typeof UPDATE_SCAN_INTERVALS)[number]) ? UPDATE_SCAN_INTERVALS : [...UPDATE_SCAN_INTERVALS, draft.updateScanIntervalHours].sort((left, right) => left - right))
                  .map((hours) => <option key={hours} value={hours}>{formatScanInterval(hours)}</option>)}
              </select>
              </label>
              <p id="update-scan-interval-help">A device that’s offline at its time scans within an hour of connecting again. Scan policies and Scan now add scans of their own.</p>
            </section>
            <section className="settings-section" id="settings-remote-sessions" role="tabpanel" aria-labelledby="settings-tab-remote-sessions" hidden={settingsTab !== "remote-sessions"} tabIndex={0}>
              <h2>Remote sessions</h2>
              <p>Defaults for new connections.</p>
              <label>
                <input type="checkbox" checked={draft.displayBorder} onChange={(event) => updateDraft({ displayBorder: event.target.checked })} /> Highlight the viewed monitor on the device</label>
              <label>
                <input type="checkbox" checked={draft.preventIdleLock} onChange={(event) => updateDraft({ preventIdleLock: event.target.checked })} /> Keep devices from locking while idle</label>
              <label className="setting-sub">
                <input type="checkbox" checked={draft.allowIdleOverride} onChange={(event) => updateDraft({ allowIdleOverride: event.target.checked })} /> Let technicians change this per session</label>
              <label htmlFor="idle-disconnect">Disconnect idle technicians after<select id="idle-disconnect" value={draft.idleDisconnectMinutes ?? ""} onChange={(event) => updateDraft({ idleDisconnectMinutes: event.target.value === "" ? null : Number(event.target.value) })} aria-describedby="idle-disconnect-help">
                <option value="">{formatIdleDisconnect(null)}</option>
                {IDLE_DISCONNECT_MINUTES.map((minutes) => <option key={minutes} value={minutes}>{formatIdleDisconnect(minutes)}</option>)}
              </select>
              </label>
              <p id="idle-disconnect-help">No keyboard, mouse or chat input for this long ends the session.</p>
              <label className="setting-sub">
                <input type="checkbox" checked={draft.allowIdleDisconnectOverride} onChange={(event) => updateDraft({ allowIdleDisconnectOverride: event.target.checked })} aria-describedby="idle-disconnect-help" /> Let technicians change this per session</label>
              <label>
                <input type="checkbox" checked={draft.clearClipboardOnClose} onChange={(event) => updateDraft({ clearClipboardOnClose: event.target.checked })} /> Clear the device’s clipboard when a session ends</label>
              <label className="setting-sub">
                <input type="checkbox" checked={draft.allowClearClipboardOverride} onChange={(event) => updateDraft({ allowClearClipboardOverride: event.target.checked })} /> Let technicians change this per session</label>
              <label>
                <input type="checkbox" checked={draft.credentialPassthrough} onChange={(event) => updateDraft({ credentialPassthrough: event.target.checked })} aria-describedby="credential-passthrough-help" /> Allow credential passthrough</label>
              <p id="credential-passthrough-help">Technicians with the credentials.use permission can fill stored credentials into sign-in, lock screen, UAC, macOS authorization and polkit password prompts during remote sessions.</p>
              <label>
                <input type="checkbox" checked={draft.sessionBanner} onChange={(event) => updateDraft({ sessionBanner: event.target.checked })} aria-describedby="session-banner-help" /> Show a banner on the device while connected</label>
              <p id="session-banner-help">Technicians can’t turn it off. Chat still appears without it.</p>
            </section>
            <section className="settings-section" id="settings-quick-support" role="tabpanel" aria-labelledby="settings-tab-quick-support" hidden={settingsTab !== "quick-support"} tabIndex={0}>
              <h2>Quick Support</h2>
              <p>One-time help for computers that aren’t enrolled, with a code from a technician.</p>
              <label>
                <input type="checkbox" checked={draft.quickSupport} onChange={(event) => updateDraft({ quickSupport: event.target.checked })} aria-describedby="quick-support-help" /> Let technicians give support codes</label>
              <p id="quick-support-help">Opens this server’s /support page to anyone, without signing in: it gives out the support program, which asks for a code. Technicians also need the sessions.quick_support permission. Turning it off ends the support sessions that are open.</p>
            </section>
            <section className="settings-section" id="settings-terminals" role="tabpanel" aria-labelledby="settings-tab-terminals" hidden={settingsTab !== "terminals"} tabIndex={0}>
              <h2>Terminals</h2>
              <p>Shells technicians open on devices from the website.</p>
              <label htmlFor="terminal-idle-timeout">Close idle terminals after<select id="terminal-idle-timeout" value={draft.terminalIdleTimeoutMinutes} onChange={(event) => updateDraft({ terminalIdleTimeoutMinutes: Number(event.target.value) })} aria-describedby="terminal-idle-timeout-help">
                {(TERMINAL_IDLE_TIMEOUT_MINUTES.includes(draft.terminalIdleTimeoutMinutes as (typeof TERMINAL_IDLE_TIMEOUT_MINUTES)[number]) ? TERMINAL_IDLE_TIMEOUT_MINUTES : [...TERMINAL_IDLE_TIMEOUT_MINUTES, draft.terminalIdleTimeoutMinutes].sort((left, right) => left - right))
                  .map((minutes) => <option key={minutes} value={minutes}>{formatIdleDisconnect(minutes)}</option>)}
              </select>
              </label>
              <p id="terminal-idle-timeout-help">A terminal with no keyboard input for this long is closed, and its shell ends on the device. Output alone doesn’t keep it open.</p>
            </section>
            <section className="settings-section" id="settings-files" role="tabpanel" aria-labelledby="settings-tab-files" hidden={settingsTab !== "files"} tabIndex={0}>
              <h2>Files</h2>
              <p>Downloads and uploads in the file browser.</p>
              <label htmlFor="file-transfer-limit">Largest transfer<select id="file-transfer-limit" value={draft.fileTransferLimitMb} onChange={(event) => updateDraft({ fileTransferLimitMb: Number(event.target.value) })} aria-describedby="file-transfer-limit-help">
                {(FILE_TRANSFER_LIMITS_MB.includes(draft.fileTransferLimitMb as (typeof FILE_TRANSFER_LIMITS_MB)[number]) ? FILE_TRANSFER_LIMITS_MB : [...FILE_TRANSFER_LIMITS_MB, draft.fileTransferLimitMb].sort((left, right) => left - right))
                  .map((megabytes) => <option key={megabytes} value={megabytes}>{formatTransferLimit(megabytes)}</option>)}
              </select>
              </label>
              <p id="file-transfer-limit-help">The largest file a technician can download from a device or upload to one, and the most a folder downloaded as a ZIP archive can hold. Transfers stream through this server without being stored.</p>
            </section>
            <section className="settings-section" id="settings-blackout" role="tabpanel" aria-labelledby="settings-tab-blackout" hidden={settingsTab !== "blackout"} tabIndex={0}>
              <h2>Blackout message</h2>
              <p>Shown on the device while its screen is blacked out.</p>
              <label htmlFor="blackout-message">Message<textarea id="blackout-message" {...NOT_A_LOGIN_FIELD} rows={4} required maxLength={2048} value={draft.blackoutMessage} onChange={(event) => updateDraft({ blackoutMessage: event.target.value })} aria-describedby="blackout-message-help" />
              </label>
              <p id="blackout-message-help">{"{user_name}"} becomes the technician’s name. Up to 2 KB.</p>
              <div className="blackout-preview" aria-label="Blackout message preview">{draft.blackoutMessage.replaceAll("{user_name}", displayName)}</div>
              <button type="button" className="secondary-button" onClick={() => updateDraft({ blackoutMessage: DEFAULT_BLACKOUT_MESSAGE })}>Restore default message</button>
            </section>
            <section className="settings-section" id="settings-connection-notification" role="tabpanel" aria-labelledby="settings-tab-connection-notification" hidden={settingsTab !== "connection-notification"} tabIndex={0}>
              <h2>Connection notification</h2>
              <p>Shown on the device’s main monitor when a technician connects.</p>
              <label>
                <input type="checkbox" checked={draft.connectionNotification} onChange={(event) => updateDraft({ connectionNotification: event.target.checked })} /> Notify the device’s user when a technician connects</label>
              <label>
                <input type="checkbox" checked={draft.backgroundConnectionNotification} onChange={(event) => updateDraft({ backgroundConnectionNotification: event.target.checked })} /> Also notify for background connections</label>
                                          <label htmlFor="connection-notification-message">Message<textarea id="connection-notification-message" {...NOT_A_LOGIN_FIELD} rows={3} required maxLength={512} value={draft.connectionNotificationMessage} onChange={(event) => updateDraft({ connectionNotificationMessage: event.target.value })} aria-describedby="connection-notification-message-help" />
              </label>
              <p id="connection-notification-message-help">{"{user_name}"} becomes the technician’s name. Up to 512 bytes.</p>
              <div className="connection-notification-preview" aria-label="Connection notification preview">
                <strong>Remote session started</strong>
                <span>{draft.connectionNotificationMessage.replaceAll("{user_name}", displayName)}</span>
              </div>
              <button type="button" className="secondary-button" onClick={() => updateDraft({ connectionNotificationMessage: DEFAULT_CONNECTION_NOTIFICATION_MESSAGE })}>Restore default message</button>
            </section>
            <ConnectionApprovalSection draft={draft} updateDraft={updateDraft} displayName={displayName} hidden={settingsTab !== "connection-approval"} />
          </fieldset>
          {settingsTab !== "agent-updates" && <>
          {settingsTab !== "general" && !instanceNameValid && <p role="alert">Check the server name before saving: it needs 1 to {MAX_INSTANCE_NAME_LENGTH} characters.</p>}
          {settingsTab !== "blackout" && !blackoutMessageValid && <p role="alert">Check the blackout message before saving: it must contain text and be no larger than 2 KB.</p>}
          {settingsTab !== "connection-notification" && !notificationMessageValid && <p role="alert">Check the connection notification message before saving: it must contain text and be no larger than 512 bytes.</p>}
          {settingsTab !== "connection-approval" && !approvalValid && <p role="alert">Check the connection approval settings before saving.</p>}
          {overwrites.length > 0 && (
            <div className="notice-banner" role="alert">
              <TriangleAlert size={16} aria-hidden="true" />
              <span>Someone else changed {overwrites.length === 1 ? "a setting" : "settings"} you have edited: {overwrites.map((name) => `“${SETTING_LABELS[name]}”`).join(", ")}. Saving replaces their change with yours.</span>
              <button type="button" className="secondary-button" disabled={isSaving} onClick={() => { discardDraft(); setSaveError(null); }}>Discard my changes</button>
            </div>
          )}
          <div className="settings-save">
            {saveError && <p className="settings-save-error" role="alert">{saveError}</p>}
            <button className="primary-button" disabled={isSaving || !instanceNameValid || !blackoutMessageValid || !notificationMessageValid || !approvalValid || !isDirty}>{isSaving && <LoaderCircle size={16} className="spin" />} Save settings</button>
          </div>
          {settingsNotice && <p role="status" className="session-notice">{settingsNotice}</p>}
          </>}
        </form>
        {/* Outside the form: it saves each change itself. */}
        <AgentRolloutSection hidden={settingsTab !== "agent-updates"} />
      </>}
    </CategoryPage>
  );
}

function ConnectionApprovalSection({ draft, updateDraft, displayName, hidden }: {
  draft: SettingsDraft;
  updateDraft: (change: Partial<SettingsDraft>) => void;
  displayName: string;
  hidden: boolean;
}) {
  const refuse = draft.connectionApprovalRefuseUnanswered;
  return (
    <section className="settings-section" id="settings-connection-approval" role="tabpanel" aria-labelledby="settings-tab-connection-approval" hidden={hidden} tabIndex={0}>
      <h2>Connection approval</h2>
      <p>The device’s user accepts or denies each connection first.</p>
      <label>
        <input type="checkbox" checked={draft.connectionApproval} onChange={(event) => updateDraft({ connectionApproval: event.target.checked })} aria-describedby="connection-approval-help" /> Ask the device’s user to approve each connection</label>
      <p id="connection-approval-help">Includes background connections. Reconnecting to the same session doesn’t ask again.</p>
      <label htmlFor="connection-approval-message">Message<textarea id="connection-approval-message" {...NOT_A_LOGIN_FIELD} rows={3} required maxLength={512} value={draft.connectionApprovalMessage} onChange={(event) => updateDraft({ connectionApprovalMessage: event.target.value })} aria-describedby="connection-approval-message-help" />
      </label>
      <p id="connection-approval-message-help">{"{user_name}"} becomes the technician’s name; their reason appears below. Up to 512 bytes.</p>
      {!isConnectionApprovalMessageValid(draft.connectionApprovalMessage) && <p role="alert">The prompt message must contain text and be no larger than 512 bytes.</p>}
      <div className="connection-approval-preview" aria-label="Connection approval preview">
        <strong>Remote connection request</strong>
        <span>{draft.connectionApprovalMessage.replaceAll("{user_name}", displayName)}</span>
        <span className="connection-approval-reason">Reason: Checking the printer queue</span>
        <small>{refuse ? "Refuses" : "Accepts"} automatically in {numberInputValue(draft.connectionApprovalTimeoutSeconds)} seconds.</small>
        <span className="connection-approval-buttons" aria-hidden="true"><span>Deny</span><span>Accept</span></span>
      </div>
      <button type="button" className="secondary-button" onClick={() => updateDraft({ connectionApprovalMessage: DEFAULT_CONNECTION_APPROVAL_MESSAGE })}>Restore default message</button>
      <label htmlFor="connection-approval-unanswered">When nobody answers<select id="connection-approval-unanswered" value={refuse ? "refuse" : "connect"} onChange={(event) => updateDraft({ connectionApprovalRefuseUnanswered: event.target.value === "refuse" })} aria-describedby="connection-approval-unanswered-help">
        <option value="connect">Connect anyway</option>
        <option value="refuse">Refuse the connection</option>
      </select>
      </label>
      <p id="connection-approval-unanswered-help">{refuse
        ? "Only a person at the device can let a technician in, so unattended devices can’t be reached with a remote session."
        : "Unattended devices stay reachable."}</p>
      <label htmlFor="connection-approval-timeout">Wait for an answer (seconds)<input id="connection-approval-timeout" type="number" inputMode="numeric" required min={MIN_CONNECTION_APPROVAL_TIMEOUT_SECONDS} max={MAX_CONNECTION_APPROVAL_TIMEOUT_SECONDS} step={1} value={numberInputValue(draft.connectionApprovalTimeoutSeconds)} onChange={(event) => updateDraft({ connectionApprovalTimeoutSeconds: event.target.valueAsNumber })} aria-describedby="connection-approval-timeout-help" aria-invalid={!isConnectionApprovalTimeoutValid(draft.connectionApprovalTimeoutSeconds)} />
      </label>
      <p id="connection-approval-timeout-help">{MIN_CONNECTION_APPROVAL_TIMEOUT_SECONDS} to {MAX_CONNECTION_APPROVAL_TIMEOUT_SECONDS} seconds. Then the device {refuse ? "refuses" : "accepts"} the connection.</p>
      <label htmlFor="connection-approval-lock-idle">Don’t wait when locked and idle for (seconds)<input id="connection-approval-lock-idle" type="number" inputMode="numeric" required min={0} max={MAX_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS} step={1} value={numberInputValue(draft.connectionApprovalLockIdleSeconds)} onChange={(event) => updateDraft({ connectionApprovalLockIdleSeconds: event.target.valueAsNumber })} aria-describedby="connection-approval-lock-idle-help" aria-invalid={!isConnectionApprovalLockIdleValid(draft.connectionApprovalLockIdleSeconds)} />
      </label>
      <p id="connection-approval-lock-idle-help">0 to {MAX_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS} seconds. Nobody is there to answer, so the device {refuse ? "refuses" : "accepts"} at once. 0 never waits while it is locked or nobody is signed in.</p>
    </section>
  );
}
