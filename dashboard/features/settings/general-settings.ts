// The server's settings: drafts, validation and tab navigation. Imports
// carry the .ts extension so node:test can load this module directly.
import { DEFAULT_IDLE_TIMEOUT_MINUTES } from "../session/idle-session.ts";

// GET /v1/settings
export type GeneralSettings = {
  instance_name: string;
  dashboard_idle_timeout_minutes: number;
  blackout_message: string;
  display_border: boolean;
  prevent_idle_lock: boolean;
  allow_idle_override: boolean;
  session_banner: boolean;
  connection_notification: boolean;
  background_connection_notification: boolean;
  connection_notification_message: string;
  // Minutes a remote session may sit idle before it is disconnected; null never disconnects.
  idle_disconnect_minutes: number | null;
  allow_idle_disconnect_override: boolean;
  clear_clipboard_on_close: boolean;
  allow_clear_clipboard_override: boolean;
  // Technicians with credentials.use may fill stored credentials into
  // Windows prompts during remote sessions.
  credential_passthrough: boolean;
  connection_approval: boolean;
  connection_approval_message: string;
  connection_approval_timeout_seconds: number;
  connection_approval_lock_idle_seconds: number;
  connection_approval_refuse_unanswered: boolean;
  // Devices look for operating system updates this often; 0 only when asked
  // or by policies.
  update_scan_interval_hours: number;
  // Terminals with no input for this long are closed.
  terminal_idle_timeout_minutes: number;
  // The largest file the file browser downloads or uploads, in MB.
  file_transfer_limit_mb: number;
  // Technicians may help computers that are not enrolled.
  quick_support: boolean;
  updated_at: number;
};

// The server's limit on the instance name, in characters.
export const MAX_INSTANCE_NAME_LENGTH = 120;

export const DEFAULT_BLACKOUT_MESSAGE = "This machine is under maintenance by {user_name}.";
export const MAX_BLACKOUT_MESSAGE_BYTES = 2048;
export const DEFAULT_CONNECTION_NOTIFICATION_MESSAGE = "{user_name} has connected to this computer.";
export const MAX_CONNECTION_NOTIFICATION_MESSAGE_BYTES = 512;
export const DEFAULT_CONNECTION_APPROVAL_MESSAGE = "{user_name} would like to connect.";
export const MAX_CONNECTION_APPROVAL_MESSAGE_BYTES = 512;
export const DEFAULT_CONNECTION_APPROVAL_TIMEOUT_SECONDS = 30;
export const MIN_CONNECTION_APPROVAL_TIMEOUT_SECONDS = 5;
export const MAX_CONNECTION_APPROVAL_TIMEOUT_SECONDS = 300;
export const DEFAULT_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS = 60;
export const MAX_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS = 3600;

export const DEFAULT_UPDATE_SCAN_INTERVAL_HOURS = 24;
export const MAX_UPDATE_SCAN_INTERVAL_HOURS = 168;
// The scan intervals the website offers, in hours; 0 turns scheduled scans off.
export const UPDATE_SCAN_INTERVALS = [0, 6, 12, 24, 48, 72, 168] as const;

export function formatScanInterval(hours: number) {
  if (hours === 0) return "Only when asked or by a policy";
  if (hours % 24 === 0) return hours === 24 ? "Every day" : hours === 168 ? "Every week" : `Every ${hours / 24} days`;
  return hours === 1 ? "Every hour" : `Every ${hours} hours`;
}

// The server accepts only these idle times, in minutes, or null for never.
export const IDLE_DISCONNECT_MINUTES = [5, 10, 15, 30, 60, 120, 240, 480] as const;

// Terminals close after one of these idle times, in minutes.
export const TERMINAL_IDLE_TIMEOUT_MINUTES = [5, 10, 15, 30, 60, 120, 240, 480] as const;
export const DEFAULT_TERMINAL_IDLE_TIMEOUT_MINUTES = 30;

// The file browser's transfer limits on offer, in MB, up to 1 TB.
export const FILE_TRANSFER_LIMITS_MB = [100, 512, 1024, 2048, 4096, 10240, 51200, 102400, 1048576] as const;
export const DEFAULT_FILE_TRANSFER_LIMIT_MB = 4096;

export function formatTransferLimit(megabytes: number) {
  if (megabytes >= 1024 * 1024 && megabytes % (1024 * 1024) === 0) return `${megabytes / (1024 * 1024)} TB`;
  if (megabytes >= 1024 && megabytes % 1024 === 0) return `${megabytes / 1024} GB`;
  return `${megabytes} MB`;
}

export function formatIdleDisconnect(minutes: number | null) {
  if (minutes === null) return "Never";
  if (minutes < 60) return `${minutes} minutes`;
  const hours = minutes / 60;
  return `${hours} ${hours === 1 ? "hour" : "hours"}`;
}

export const SETTINGS_TABS = [
  { id: "general", label: "General" },
  { id: "agent-updates", label: "Agent updates" },
  { id: "remote-sessions", label: "Remote sessions" },
  { id: "quick-support", label: "Quick Support" },
  { id: "terminals", label: "Terminals" },
  { id: "files", label: "Files" },
  { id: "blackout", label: "Blackout message" },
  { id: "connection-notification", label: "Connection notification" },
  { id: "connection-approval", label: "Connection approval" },
] as const;
export type SettingsTab = (typeof SETTINGS_TABS)[number]["id"];

export type SettingsDraft = {
  instanceName: string;
  idleTimeoutMinutes: number;
  blackoutMessage: string;
  displayBorder: boolean;
  preventIdleLock: boolean;
  allowIdleOverride: boolean;
  idleDisconnectMinutes: number | null;
  allowIdleDisconnectOverride: boolean;
  clearClipboardOnClose: boolean;
  allowClearClipboardOverride: boolean;
  credentialPassthrough: boolean;
  sessionBanner: boolean;
  connectionNotification: boolean;
  backgroundConnectionNotification: boolean;
  connectionNotificationMessage: string;
  connectionApproval: boolean;
  connectionApprovalMessage: string;
  connectionApprovalTimeoutSeconds: number;
  connectionApprovalLockIdleSeconds: number;
  connectionApprovalRefuseUnanswered: boolean;
  updateScanIntervalHours: number;
  terminalIdleTimeoutMinutes: number;
  fileTransferLimitMb: number;
  quickSupport: boolean;
};

// The saved values, or the defaults a server starts with.
export function draftFromSettings(settings: GeneralSettings | null | undefined): SettingsDraft {
  return {
    instanceName: settings?.instance_name ?? "",
    idleTimeoutMinutes: settings?.dashboard_idle_timeout_minutes ?? DEFAULT_IDLE_TIMEOUT_MINUTES,
    blackoutMessage: settings?.blackout_message ?? DEFAULT_BLACKOUT_MESSAGE,
    displayBorder: settings?.display_border ?? true,
    preventIdleLock: settings?.prevent_idle_lock ?? true,
    allowIdleOverride: settings?.allow_idle_override ?? true,
    idleDisconnectMinutes: settings?.idle_disconnect_minutes ?? null,
    allowIdleDisconnectOverride: settings?.allow_idle_disconnect_override ?? true,
    clearClipboardOnClose: settings?.clear_clipboard_on_close ?? true,
    allowClearClipboardOverride: settings?.allow_clear_clipboard_override ?? true,
    credentialPassthrough: settings?.credential_passthrough ?? false,
    sessionBanner: settings?.session_banner ?? true,
    connectionNotification: settings?.connection_notification ?? true,
    backgroundConnectionNotification: settings?.background_connection_notification ?? false,
    connectionNotificationMessage: settings?.connection_notification_message ?? DEFAULT_CONNECTION_NOTIFICATION_MESSAGE,
    connectionApproval: settings?.connection_approval ?? false,
    connectionApprovalMessage: settings?.connection_approval_message ?? DEFAULT_CONNECTION_APPROVAL_MESSAGE,
    connectionApprovalTimeoutSeconds: settings?.connection_approval_timeout_seconds ?? DEFAULT_CONNECTION_APPROVAL_TIMEOUT_SECONDS,
    connectionApprovalLockIdleSeconds: settings?.connection_approval_lock_idle_seconds ?? DEFAULT_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS,
    connectionApprovalRefuseUnanswered: settings?.connection_approval_refuse_unanswered ?? false,
    updateScanIntervalHours: settings?.update_scan_interval_hours ?? DEFAULT_UPDATE_SCAN_INTERVAL_HOURS,
    terminalIdleTimeoutMinutes: settings?.terminal_idle_timeout_minutes ?? DEFAULT_TERMINAL_IDLE_TIMEOUT_MINUTES,
    fileTransferLimitMb: settings?.file_transfer_limit_mb ?? DEFAULT_FILE_TRANSFER_LIMIT_MB,
    quickSupport: settings?.quick_support ?? false,
  };
}

// The settings, by the server's names, that saving `draft` would change from
// `settings`.
export function changedSettings(draft: SettingsDraft, settings: GeneralSettings): SettingName[] {
  const body = settingsBody(draft);
  return SETTING_NAMES.filter((name) => !Object.is(body[name], settings[name]));
}

export const draftMatchesSettings = (draft: SettingsDraft, settings: GeneralSettings) => changedSettings(draft, settings).length === 0;

// `draft`, made from `from`, over newer settings: its edits stay and every
// other setting takes its new value. `conflicts` are the edited settings that
// someone else changed too, to something else.
export function rebaseDraft(draft: SettingsDraft, from: GeneralSettings, to: GeneralSettings) {
  const body = settingsBody(draft);
  const edited = changedSettings(draft, from).filter((name) => !Object.is(body[name], to[name]));
  return {
    draft: draftFromSettings({ ...to, ...pick(body, edited) }),
    conflicts: edited.filter((name) => !Object.is(from[name], to[name])),
  };
}

function pick(source: SettingsBody, names: readonly SettingName[]): Partial<SettingsBody> {
  return Object.fromEntries(names.map((name) => [name, source[name]]));
}

function isTemplateValid(message: string, maxBytes: number) {
  return Boolean(message.trim()) && new TextEncoder().encode(message).length <= maxBytes;
}

// The server stores at most 2 KB of UTF-8 and requires visible text.
export function isBlackoutMessageValid(message: string) {
  return isTemplateValid(message, MAX_BLACKOUT_MESSAGE_BYTES);
}

// The notification is a small popup, so the server allows only 512 bytes.
export function isConnectionNotificationMessageValid(message: string) {
  return isTemplateValid(message, MAX_CONNECTION_NOTIFICATION_MESSAGE_BYTES);
}

// The approval prompt is a small popup too, with the same limit.
export function isConnectionApprovalMessageValid(message: string) {
  return isTemplateValid(message, MAX_CONNECTION_APPROVAL_MESSAGE_BYTES);
}

function isWholeNumberBetween(value: number, min: number, max: number) {
  return Number.isInteger(value) && value >= min && value <= max;
}

// Seconds the user has to answer before the connection is accepted for them.
export function isConnectionApprovalTimeoutValid(seconds: number) {
  return isWholeNumberBetween(seconds, MIN_CONNECTION_APPROVAL_TIMEOUT_SECONDS, MAX_CONNECTION_APPROVAL_TIMEOUT_SECONDS);
}

// Seconds a locked computer must have been idle to accept at once; 0 accepts
// whenever it is locked.
export function isConnectionApprovalLockIdleValid(seconds: number) {
  return isWholeNumberBetween(seconds, 0, MAX_CONNECTION_APPROVAL_LOCK_IDLE_SECONDS);
}

// The server trims the name and needs 1 to 120 characters, none of them
// control characters.
export function isInstanceNameValid(name: string) {
  const trimmed = name.trim();
  // eslint-disable-next-line no-control-regex
  return Boolean(trimmed) && Array.from(trimmed).length <= MAX_INSTANCE_NAME_LENGTH && !/[\u0000-\u001f\u007f-\u009f]/u.test(trimmed);
}

// Whether every approval setting can be saved.
export function isConnectionApprovalDraftValid(draft: SettingsDraft) {
  return isConnectionApprovalMessageValid(draft.connectionApprovalMessage)
    && isConnectionApprovalTimeoutValid(draft.connectionApprovalTimeoutSeconds)
    && isConnectionApprovalLockIdleValid(draft.connectionApprovalLockIdleSeconds);
}

// Every setting in `draft` by the server's name.
function settingsBody(draft: SettingsDraft) {
  return {
    instance_name: draft.instanceName.trim(),
    dashboard_idle_timeout_minutes: draft.idleTimeoutMinutes,
    blackout_message: draft.blackoutMessage,
    display_border: draft.displayBorder,
    prevent_idle_lock: draft.preventIdleLock,
    allow_idle_override: draft.allowIdleOverride,
    idle_disconnect_minutes: draft.idleDisconnectMinutes,
    allow_idle_disconnect_override: draft.allowIdleDisconnectOverride,
    clear_clipboard_on_close: draft.clearClipboardOnClose,
    allow_clear_clipboard_override: draft.allowClearClipboardOverride,
    credential_passthrough: draft.credentialPassthrough,
    session_banner: draft.sessionBanner,
    connection_notification: draft.connectionNotification,
    background_connection_notification: draft.backgroundConnectionNotification,
    connection_notification_message: draft.connectionNotificationMessage,
    connection_approval: draft.connectionApproval,
    connection_approval_message: draft.connectionApprovalMessage,
    connection_approval_timeout_seconds: draft.connectionApprovalTimeoutSeconds,
    connection_approval_lock_idle_seconds: draft.connectionApprovalLockIdleSeconds,
    connection_approval_refuse_unanswered: draft.connectionApprovalRefuseUnanswered,
    update_scan_interval_hours: draft.updateScanIntervalHours,
    terminal_idle_timeout_minutes: draft.terminalIdleTimeoutMinutes,
    file_transfer_limit_mb: draft.fileTransferLimitMb,
    quick_support: draft.quickSupport,
  };
}

type SettingsBody = ReturnType<typeof settingsBody>;
export type SettingName = keyof SettingsBody;

// What each setting is called when the page says someone else changed it.
export const SETTING_LABELS: Record<SettingName, string> = {
  instance_name: "Server name",
  dashboard_idle_timeout_minutes: "Sign out browsers inactive for",
  blackout_message: "Blackout message",
  display_border: "Highlight the viewed monitor",
  prevent_idle_lock: "Keep devices from locking",
  allow_idle_override: "Let technicians change locking",
  idle_disconnect_minutes: "Disconnect idle technicians after",
  allow_idle_disconnect_override: "Let technicians change the idle disconnect",
  clear_clipboard_on_close: "Clear the device’s clipboard",
  allow_clear_clipboard_override: "Let technicians change clearing the clipboard",
  credential_passthrough: "Allow credential passthrough",
  session_banner: "Show a banner while connected",
  connection_notification: "Notify the device’s user",
  background_connection_notification: "Notify for background connections",
  connection_notification_message: "Connection notification message",
  connection_approval: "Ask for approval of each connection",
  connection_approval_message: "Connection approval message",
  connection_approval_timeout_seconds: "Wait for an answer",
  connection_approval_lock_idle_seconds: "Don’t wait when locked and idle",
  connection_approval_refuse_unanswered: "When nobody answers",
  update_scan_interval_hours: "Devices look for operating system updates",
  terminal_idle_timeout_minutes: "Close idle terminals after",
  file_transfer_limit_mb: "Largest transfer",
  quick_support: "Let technicians give support codes",
};
const SETTING_NAMES = Object.keys(SETTING_LABELS) as SettingName[];

// The request body for PATCH /v1/settings: only what `draft` changes, so
// saving never puts back an old copy of the rest, with the values the edits
// were made over, so the server refuses one over someone else's newer change.
export function settingsUpdate(draft: SettingsDraft, settings: GeneralSettings) {
  const changed = changedSettings(draft, settings);
  return { ...pick(settingsBody(draft), changed), expected: pick(settings, changed) };
}

// Arrow keys wrap between a list's tabs, which may be laid out in a row or a
// column; Home and End jump to the ends. Other keys return null and keep
// their default behavior.
export function tabForKey(index: number, count: number, key: string): number | null {
  if (key === "ArrowRight" || key === "ArrowDown") return (index + 1) % count;
  if (key === "ArrowLeft" || key === "ArrowUp") return (index + count - 1) % count;
  if (key === "Home") return 0;
  if (key === "End") return count - 1;
  return null;
}
