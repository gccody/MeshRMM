import assert from "node:assert/strict";
import test from "node:test";
import { eventLabel, targetLabel } from "../features/audit/model.ts";
import { backupDraft, backupDraftProblem, backupInput, backupWarning, describeTrigger } from "../features/backups/model.ts";
import { canView, navViewFor, viewForPath } from "../features/workspace/views.ts";

const settings = {
  enabled: true,
  frequency: "daily",
  time: "03:00",
  weekday: null,
  day_of_month: null,
  time_zone: "UTC",
  retention_days: 30,
  channel_ids: ["channel"],
  next_run_at: 1,
};

test("the Backups page opens to who may manage backups", () => {
  assert.equal(viewForPath("/backups"), "backups");
  assert.equal(navViewFor("backups"), "backups");
  assert.equal(canView({ permissions: ["backups.manage"], is_administrator: false }, "backups"), true);
  assert.equal(canView({ permissions: ["settings.manage"], is_administrator: false }, "backups"), false);
});

test("only failing and overdue backups are warned about", () => {
  assert.match(backupWarning("failed"), /failed/);
  assert.match(backupWarning("overdue"), /overdue/);
  for (const standing of ["ok", "waiting", "not_configured"]) assert.equal(backupWarning(standing), null);
});

test("the settings go back as they came, with the day only when it counts", () => {
  const draft = backupDraft(settings);
  assert.deepEqual(backupInput(draft), {
    enabled: true, frequency: "daily", time: "03:00", weekday: null, day_of_month: null, time_zone: "UTC", retention_days: 30, channel_ids: ["channel"],
  });
  assert.equal(backupInput({ ...draft, frequency: "weekly", weekday: 7 }).weekday, 7);
  assert.equal(backupInput({ ...draft, frequency: "monthly", dayOfMonth: "28" }).day_of_month, 28);
});

test("the form says what is wrong", () => {
  const draft = backupDraft(settings);
  assert.equal(backupDraftProblem(draft, 3650), null);
  assert.match(backupDraftProblem({ ...draft, time: "" }, 3650), /time/);
  for (const retentionDays of ["", "0", "1.5", "3651"]) assert.match(backupDraftProblem({ ...draft, retentionDays }, 3650), /1 to 3650/);
  assert.match(backupDraftProblem({ ...draft, frequency: "monthly", dayOfMonth: "31" }, 3650), /1 to 28/);
});

test("backups say who asked, on the page and in the audit log", () => {
  assert.equal(describeTrigger({ trigger: "schedule", requested_by: "backup schedule" }), "On schedule");
  assert.equal(describeTrigger({ trigger: "manual", requested_by: "ada@example.com" }), "By ada@example.com");
  const event = { action: "backup.create", target_type: "backup", target_id: "meshrmm-rmm-1.tar.gz.age", actor_user_id: null, metadata: {} };
  assert.equal(eventLabel(event), "Backed up the server");
  assert.equal(targetLabel(event), "Backup: meshrmm-rmm-1.tar.gz.age");
});
