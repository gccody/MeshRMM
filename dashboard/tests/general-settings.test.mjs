import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_BLACKOUT_MESSAGE,
  DEFAULT_CONNECTION_APPROVAL_MESSAGE,
  DEFAULT_CONNECTION_NOTIFICATION_MESSAGE,
  IDLE_DISCONNECT_MINUTES,
  SETTINGS_TABS,
  SETTING_LABELS,
  changedSettings,
  draftFromSettings,
  draftMatchesSettings,
  formatIdleDisconnect,
  isBlackoutMessageValid,
  isConnectionApprovalDraftValid,
  isConnectionApprovalLockIdleValid,
  isConnectionApprovalMessageValid,
  isConnectionApprovalTimeoutValid,
  isConnectionNotificationMessageValid,
  isInstanceNameValid,
  rebaseDraft,
  settingsUpdate,
  tabForKey,
} from "../features/settings/general-settings.ts";
import { DEFAULT_IDLE_TIMEOUT_MINUTES } from "../features/session/idle-session.ts";

const company = {
  instance_name: "Acme IT",
  updated_at: 1,
  dashboard_idle_timeout_minutes: 30,
  blackout_message: "Back soon, {user_name}.",
  display_border: false,
  prevent_idle_lock: false,
  allow_idle_override: true,
  idle_disconnect_minutes: 15,
  allow_idle_disconnect_override: false,
  clear_clipboard_on_close: false,
  allow_clear_clipboard_override: false,
  credential_passthrough: true,
  session_banner: false,
  connection_notification: false,
  background_connection_notification: true,
  connection_notification_message: "{user_name} is here.",
  connection_approval: true,
  connection_approval_message: "{user_name} asks to connect.",
  connection_approval_timeout_seconds: 45,
  connection_approval_lock_idle_seconds: 0,
  connection_approval_refuse_unanswered: true,
  update_scan_interval_hours: 12,
  terminal_idle_timeout_minutes: 60,
  file_transfer_limit_mb: 1024,
  quick_support: true,
};

test("drafts start from the saved settings, or the defaults before they load", () => {
  assert.deepEqual(draftFromSettings(company), {
    instanceName: "Acme IT",
    idleTimeoutMinutes: 30,
    blackoutMessage: "Back soon, {user_name}.",
    displayBorder: false,
    preventIdleLock: false,
    allowIdleOverride: true,
    idleDisconnectMinutes: 15,
    allowIdleDisconnectOverride: false,
    clearClipboardOnClose: false,
    allowClearClipboardOverride: false,
    credentialPassthrough: true,
    sessionBanner: false,
    connectionNotification: false,
    backgroundConnectionNotification: true,
    connectionNotificationMessage: "{user_name} is here.",
    connectionApproval: true,
    connectionApprovalMessage: "{user_name} asks to connect.",
    connectionApprovalTimeoutSeconds: 45,
    connectionApprovalLockIdleSeconds: 0,
    connectionApprovalRefuseUnanswered: true,
    updateScanIntervalHours: 12,
    terminalIdleTimeoutMinutes: 60,
    fileTransferLimitMb: 1024,
    quickSupport: true,
  });
  assert.deepEqual(draftFromSettings(null), {
    instanceName: "",
    idleTimeoutMinutes: DEFAULT_IDLE_TIMEOUT_MINUTES,
    blackoutMessage: DEFAULT_BLACKOUT_MESSAGE,
    displayBorder: true,
    preventIdleLock: true,
    allowIdleOverride: true,
    idleDisconnectMinutes: null,
    allowIdleDisconnectOverride: true,
    clearClipboardOnClose: true,
    allowClearClipboardOverride: true,
    credentialPassthrough: false,
    sessionBanner: true,
    connectionNotification: true,
    backgroundConnectionNotification: false,
    connectionNotificationMessage: DEFAULT_CONNECTION_NOTIFICATION_MESSAGE,
    connectionApproval: false,
    connectionApprovalMessage: DEFAULT_CONNECTION_APPROVAL_MESSAGE,
    connectionApprovalTimeoutSeconds: 30,
    connectionApprovalLockIdleSeconds: 60,
    connectionApprovalRefuseUnanswered: false,
    updateScanIntervalHours: 24,
    terminalIdleTimeoutMinutes: 30,
    fileTransferLimitMb: 4096,
    quickSupport: false,
  });
});

test("saving is offered only when a draft differs from the saved settings", () => {
  const draft = draftFromSettings(company);
  assert.equal(draftMatchesSettings(draft, company), true);
  for (const change of [
    { instanceName: "Acme Support" },
    { idleTimeoutMinutes: 60 },
    { blackoutMessage: "Maintenance" },
    { displayBorder: true },
    { preventIdleLock: true },
    { allowIdleOverride: false },
    { idleDisconnectMinutes: null },
    { idleDisconnectMinutes: 30 },
    { allowIdleDisconnectOverride: true },
    { clearClipboardOnClose: true },
    { allowClearClipboardOverride: true },
    { credentialPassthrough: false },
    { sessionBanner: true },
    { connectionNotification: true },
    { backgroundConnectionNotification: false },
    { connectionNotificationMessage: "Hello" },
    { updateScanIntervalHours: 0 },
    { terminalIdleTimeoutMinutes: 30 },
    { fileTransferLimitMb: 4096 },
    { quickSupport: false },
    { connectionApproval: false },
    { connectionApprovalMessage: "Hello" },
    { connectionApprovalTimeoutSeconds: 30 },
    { connectionApprovalLockIdleSeconds: 60 },
    { connectionApprovalRefuseUnanswered: false },
  ]) {
    assert.equal(draftMatchesSettings({ ...draft, ...change }, company), false, JSON.stringify(change));
  }
});

test("the blackout message needs visible text and at most 2 KB of UTF-8", () => {
  assert.equal(isBlackoutMessageValid(DEFAULT_BLACKOUT_MESSAGE), true);
  assert.equal(isBlackoutMessageValid(""), false);
  assert.equal(isBlackoutMessageValid("  \n "), false);
  assert.equal(isBlackoutMessageValid("a".repeat(2048)), true);
  assert.equal(isBlackoutMessageValid("a".repeat(2049)), false);
  // "é" is two bytes in UTF-8, so 1,025 of them exceed the limit.
  assert.equal(isBlackoutMessageValid("é".repeat(1024)), true);
  assert.equal(isBlackoutMessageValid("é".repeat(1025)), false);
});

test("the connection notification message needs visible text and at most 512 bytes of UTF-8", () => {
  assert.equal(isConnectionNotificationMessageValid(DEFAULT_CONNECTION_NOTIFICATION_MESSAGE), true);
  assert.equal(isConnectionNotificationMessageValid(" \n "), false);
  assert.equal(isConnectionNotificationMessageValid("a".repeat(512)), true);
  assert.equal(isConnectionNotificationMessageValid("a".repeat(513)), false);
  assert.equal(isConnectionNotificationMessageValid("é".repeat(256)), true);
  assert.equal(isConnectionNotificationMessageValid("é".repeat(257)), false);
});

test("approval settings need a short message and whole seconds in range", () => {
  assert.equal(DEFAULT_CONNECTION_APPROVAL_MESSAGE, "{user_name} would like to connect.");
  assert.equal(isConnectionApprovalMessageValid(DEFAULT_CONNECTION_APPROVAL_MESSAGE), true);
  assert.equal(isConnectionApprovalMessageValid(" "), false);
  assert.equal(isConnectionApprovalMessageValid("é".repeat(257)), false);
  for (const [seconds, valid] of [[4, false], [5, true], [300, true], [301, false], [30.5, false], [Number.NaN, false]]) {
    assert.equal(isConnectionApprovalTimeoutValid(seconds), valid, String(seconds));
  }
  for (const [seconds, valid] of [[-1, false], [0, true], [3600, true], [3601, false], [Number.NaN, false]]) {
    assert.equal(isConnectionApprovalLockIdleValid(seconds), valid, String(seconds));
  }
  const draft = draftFromSettings(company);
  assert.equal(isConnectionApprovalDraftValid(draft), true);
  assert.equal(isConnectionApprovalDraftValid({ ...draft, connectionApprovalTimeoutSeconds: Number.NaN }), false);
  assert.equal(isConnectionApprovalDraftValid({ ...draft, connectionApprovalMessage: "" }), false);
});

test("the instance name needs 1 to 120 characters without control characters", () => {
  assert.equal(isInstanceNameValid("Acme IT"), true);
  assert.equal(isInstanceNameValid("   "), false);
  assert.equal(isInstanceNameValid("a".repeat(120)), true);
  assert.equal(isInstanceNameValid("a".repeat(121)), false);
  assert.equal(isInstanceNameValid("Acme\tIT"), false);
  // Characters, not UTF-16 units: an emoji counts once.
  assert.equal(isInstanceNameValid("😀".repeat(120)), true);
});

test("saving sends only what the draft changes, and what it was changed from", () => {
  const draft = draftFromSettings(company);
  assert.deepEqual(settingsUpdate(draft, company), { expected: {} });
  // A server's name is saved trimmed, so spaces around it are no change.
  assert.deepEqual(changedSettings({ ...draft, instanceName: " Acme IT  " }, company), []);
  assert.deepEqual(settingsUpdate({ ...draft, instanceName: "  Acme Support ", idleDisconnectMinutes: null }, company), {
    instance_name: "Acme Support",
    // Never is sent as null, which the server tells from a setting left out.
    idle_disconnect_minutes: null,
    expected: { instance_name: "Acme IT", idle_disconnect_minutes: 15 },
  });
  // Every setting can be saved, by the server's name.
  const other = {
    instance_name: "Other",
    updated_at: 2,
    dashboard_idle_timeout_minutes: 60,
    blackout_message: "Other",
    display_border: true,
    prevent_idle_lock: true,
    allow_idle_override: false,
    idle_disconnect_minutes: null,
    allow_idle_disconnect_override: true,
    clear_clipboard_on_close: true,
    allow_clear_clipboard_override: true,
    credential_passthrough: false,
    session_banner: true,
    connection_notification: true,
    background_connection_notification: false,
    connection_notification_message: "Other",
    connection_approval: false,
    connection_approval_message: "Other",
    connection_approval_timeout_seconds: 30,
    connection_approval_lock_idle_seconds: 60,
    connection_approval_refuse_unanswered: false,
    update_scan_interval_hours: 24,
    terminal_idle_timeout_minutes: 30,
    file_transfer_limit_mb: 4096,
    quick_support: false,
  };
  const saved = (settings) => Object.fromEntries(Object.entries(settings).filter(([name]) => name !== "updated_at"));
  const [before, after] = [saved(company), saved(other)];
  assert.deepEqual(settingsUpdate(draftFromSettings(other), company), { ...after, expected: before });
  assert.deepEqual(Object.keys(SETTING_LABELS).sort(), Object.keys(before).sort());
});

test("newer settings go under a draft's edits, and an edit over someone else's change is named", () => {
  const theirs = { ...company, connection_approval: false, blackout_message: "Theirs", updated_at: 2 };
  // Nothing edited: the page shows the newer settings.
  assert.deepEqual(rebaseDraft(draftFromSettings(company), company, theirs), { draft: draftFromSettings(theirs), conflicts: [] });

  // An edit to another setting stays, and saving it leaves theirs alone.
  const renamed = rebaseDraft({ ...draftFromSettings(company), instanceName: "Mine" }, company, theirs);
  assert.deepEqual(renamed, { draft: { ...draftFromSettings(theirs), instanceName: "Mine" }, conflicts: [] });
  assert.deepEqual(settingsUpdate(renamed.draft, theirs), { instance_name: "Mine", expected: { instance_name: "Acme IT" } });

  // An edit to the same one stays too, and is a conflict.
  const both = rebaseDraft({ ...draftFromSettings(company), blackoutMessage: "Mine" }, company, theirs);
  assert.equal(both.draft.blackoutMessage, "Mine");
  assert.deepEqual(both.conflicts, ["blackout_message"]);

  // Both made the same change: there's nothing left to save.
  const same = rebaseDraft({ ...draftFromSettings(company), connectionApproval: false }, company, theirs);
  assert.deepEqual(same, { draft: draftFromSettings(theirs), conflicts: [] });

  // After a save, the draft is what was saved.
  const saved = { ...company, instance_name: "Mine" };
  assert.deepEqual(rebaseDraft({ ...draftFromSettings(company), instanceName: " Mine " }, company, saved), { draft: draftFromSettings(saved), conflicts: [] });
});

test("idle disconnect choices read as durations, with never first", () => {
  assert.deepEqual(
    [null, ...IDLE_DISCONNECT_MINUTES].map(formatIdleDisconnect),
    ["Never", "5 minutes", "10 minutes", "15 minutes", "30 minutes", "1 hour", "2 hours", "4 hours", "8 hours"],
  );
});

test("arrow keys wrap between tabs and Home/End jump to the ends", () => {
  const count = SETTINGS_TABS.length;
  const last = count - 1;
  assert.equal(tabForKey(0, count, "ArrowRight"), 1);
  assert.equal(tabForKey(0, count, "ArrowDown"), 1);
  assert.equal(tabForKey(last, count, "ArrowRight"), 0);
  assert.equal(tabForKey(0, count, "ArrowLeft"), last);
  assert.equal(tabForKey(0, count, "ArrowUp"), last);
  assert.equal(tabForKey(1, count, "Home"), 0);
  assert.equal(tabForKey(0, count, "End"), last);
  assert.equal(tabForKey(0, count, "Enter"), null);
});
