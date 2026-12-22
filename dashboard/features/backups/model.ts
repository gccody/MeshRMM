// The server's own backups, as GET /v1/backups reports them, and the form
// for their settings. Imports carry the .ts extension so node:test can load
// this module directly.
import { type Frequency, MAX_DAY_OF_MONTH } from "../reports/model.ts";

export type Standing = "not_configured" | "waiting" | "ok" | "failed" | "overdue";

export type BackupRun = {
  id: string;
  trigger: "schedule" | "manual" | "cli";
  requested_by: string;
  status: "succeeded" | "failed";
  // The file's name and size, also when it reached only some destinations.
  name: string | null;
  size_bytes: number | null;
  error: string | null;
  started_at: number;
  finished_at: number;
};

export type BackupSettings = {
  enabled: boolean;
  frequency: Frequency;
  time: string;
  weekday: number | null;
  day_of_month: number | null;
  time_zone: string;
  retention_days: number;
  channel_ids: string[];
  next_run_at: number | null;
};

export type Backups = {
  standing: Standing;
  destinations: string[];
  running: { started_at: number; requested_by: string } | null;
  last_success: BackupRun | null;
  runs: BackupRun[];
  max_retention_days: number;
  channels: { id: string; name: string; enabled: boolean }[];
  email_configured: boolean;
  settings: BackupSettings;
};

export const RUN_LABELS: Record<BackupRun["status"], string> = { succeeded: "Succeeded", failed: "Failed" };

// What asked for a backup.
export function describeTrigger(run: Pick<BackupRun, "trigger" | "requested_by">) {
  if (run.trigger === "schedule") return "On schedule";
  if (run.trigger === "cli") return "From the server's command line";
  return `By ${run.requested_by}`;
}

// What every page warns those who manage backups of, or null.
export function backupWarning(standing: Standing) {
  if (standing === "failed") return "The last backup of this server failed.";
  if (standing === "overdue") return "This server's backups are overdue.";
  return null;
}

export type BackupDraft = {
  enabled: boolean;
  frequency: Frequency;
  time: string;
  weekday: number;
  dayOfMonth: string;
  timeZone: string;
  retentionDays: string;
  channelIds: string[];
};

export const backupDraft = (settings: BackupSettings): BackupDraft => ({
  enabled: settings.enabled,
  frequency: settings.frequency,
  time: settings.time,
  weekday: settings.weekday ?? 1,
  dayOfMonth: String(settings.day_of_month ?? 1),
  timeZone: settings.time_zone,
  retentionDays: String(settings.retention_days),
  channelIds: settings.channel_ids,
});

const wholeNumber = (text: string, most: number) => /^\d+$/.test(text.trim()) && Number(text) >= 1 && Number(text) <= most;

export function backupDraftProblem(draft: BackupDraft, maxRetentionDays: number) {
  if (!/^\d{2}:\d{2}$/.test(draft.time)) return "Choose a time.";
  if (draft.frequency === "monthly" && !wholeNumber(draft.dayOfMonth, MAX_DAY_OF_MONTH)) return `Choose a day of the month from 1 to ${MAX_DAY_OF_MONTH}.`;
  if (!wholeNumber(draft.retentionDays, maxRetentionDays)) return `Keep backups for 1 to ${maxRetentionDays} days.`;
  return null;
}

// What PUT /v1/backups/settings takes.
export function backupInput(draft: BackupDraft) {
  return {
    enabled: draft.enabled,
    frequency: draft.frequency,
    time: draft.time,
    weekday: draft.frequency === "weekly" ? draft.weekday : null,
    day_of_month: draft.frequency === "monthly" ? Number(draft.dayOfMonth) : null,
    time_zone: draft.timeZone,
    retention_days: Number(draft.retentionDays),
    channel_ids: draft.channelIds,
  };
}
