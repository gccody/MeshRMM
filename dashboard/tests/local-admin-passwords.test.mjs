import assert from "node:assert/strict";
import test from "node:test";
import { eventLabel, targetLabel } from "../features/audit/model.ts";
import {
  accountName,
  REVEALED_LABELS,
  accounts,
  coverage,
  everyText,
  moved,
  newPolicyDraft,
  policyDraft,
  policyInput,
  rotatesDevices,
  stateText,
  unixAccountProblem,
  windowsAccountProblem,
} from "../features/local-admin-passwords/model.ts";
import { groupPermissions } from "../features/roles/permissions.ts";
import { canView, navViewFor } from "../features/workspace/views.ts";

const policy = (changes = {}) => ({
  id: "p1", name: "Workstations", position: 0, enabled: true, target: "all", company_ids: [], tag_ids: [], tag_match: "any",
  target_names: null, windows_account: null, unix_account: null, create_account: false, enable_account: false,
  password_length: 20, character_set: "complex", rotation_days: 30, rotate_after_reveal_hours: null, revision: 1,
  created_at: 0, updated_at: 0, ...changes,
});

const status = (changes = {}) => ({
  managed: true, unmanaged_reason: null, policy: { id: "p1", name: "Workstations" }, platform: "windows",
  policy_account: null, character_set: "complex", account: "Administrator", has_password: true, set_at: 0,
  next_rotation_at: 1, pending: null, requested_at: null, rotate_after_reveal_at: null, failures: 0, retry_at: null,
  last_error: null, former_accounts: [], history: [], ...changes,
});

test("a new policy covers every device with a 20-character password rotated monthly", () => {
  const checked = policyInput({ ...newPolicyDraft(true), name: " Workstations " });
  assert.deepEqual(checked, {
    input: {
      name: "Workstations", enabled: true, target: "all", company_ids: [], tag_ids: [], tag_match: "any",
      windows_account: null, unix_account: null, create_account: false, enable_account: false,
      password_length: 20, character_set: "complex", rotation_days: 30, rotate_after_reveal_hours: null,
    },
  });
});

test("a policy is checked as the server checks it", () => {
  const draft = { ...newPolicyDraft(true), name: "P" };
  const problem = (changes) => policyInput({ ...draft, ...changes }).problem;
  assert.match(problem({ name: "  " }), /name/);
  assert.match(problem({ name: "a".repeat(121) }), /120/);
  assert.match(problem({ target: "companies" }), /company/);
  assert.match(problem({ target: "tags" }), /tag/);
  assert.match(problem({ passwordLength: "13" }), /14 to 64/);
  assert.match(problem({ passwordLength: "65" }), /14 to 64/);
  assert.match(problem({ passwordLength: "20.5" }), /14 to 64/);
  assert.equal(problem({ passwordLength: "14" }), undefined);
  assert.match(problem({ rotationDays: "0" }), /1 to 365/);
  assert.match(problem({ rotationDays: "366" }), /1 to 365/);
  assert.match(problem({ afterRevealHours: "169" }), /168/);
  assert.equal(problem({ afterRevealHours: " " }), undefined);
  assert.equal(policyInput({ ...draft, afterRevealHours: "8" }).input.rotate_after_reveal_hours, 8);
  // Only the chosen target's IDs are sent.
  const input = policyInput({ ...draft, target: "companies", companyIds: ["c1"], tagIds: ["t1"] }).input;
  assert.deepEqual([input.company_ids, input.tag_ids], [["c1"], []]);
});

test("account names follow each platform's rules", () => {
  for (const name of ["", "Administrator", "it-admin", "Admin.Local", "a".repeat(20)]) assert.equal(windowsAccountProblem(name), null, name);
  assert.match(windowsAccountProblem("a".repeat(21)), /20/);
  for (const name of ["a/b", "a\\b", "a@b", "a*b", "a\tb"]) assert.match(windowsAccountProblem(name), /can’t contain/, name);
  assert.match(windowsAccountProblem(". ."), /dots and spaces/);
  for (const name of ["", "meshadmin", "_admin", "it-admin.2"]) assert.equal(unixAccountProblem(name), null, name);
  for (const name of ["Admin", "-admin", "1admin", "ad min", "a".repeat(33)]) assert.notEqual(unixAccountProblem(name), null, name);
  assert.match(unixAccountProblem("root"), /root/);
  // Blank means the built-in Administrator, and no macOS or Linux account.
  const input = policyInput({ ...newPolicyDraft(true), name: "P", windowsAccount: "  ", unixAccount: " meshadmin " }).input;
  assert.deepEqual([input.windows_account, input.unix_account], [null, "meshadmin"]);
});

test("a saved policy edits as it was", () => {
  const saved = policy({ target: "tags", tag_ids: ["t1", "t2"], tag_match: "all", unix_account: "meshadmin", rotate_after_reveal_hours: 4 });
  const draft = policyDraft(saved);
  assert.equal(draft.afterRevealHours, "4");
  assert.equal(draft.windowsAccount, "");
  const { input } = policyInput(draft);
  assert.equal(rotatesDevices(saved, input), false);
  assert.equal(rotatesDevices(saved, { ...input, name: "Renamed", rotation_days: 7, rotate_after_reveal_hours: null }), false);
  assert.equal(rotatesDevices(saved, { ...input, password_length: 24 }), true);
  assert.equal(rotatesDevices(saved, { ...input, unix_account: null }), true);
  assert.equal(rotatesDevices(saved, { ...input, character_set: "readable" }), true);
});

test("policies are described in words", () => {
  assert.equal(coverage(policy()), "Every device");
  assert.equal(coverage(policy({ target: "companies", target_names: "Acme and Globex" })), "Devices of Acme and Globex");
  assert.equal(coverage(policy({ target: "tags", target_names: "Servers and London", tag_ids: ["a", "b"], tag_match: "all" })), "Devices tagged Servers and London (all of them)");
  assert.equal(accounts(policy()), "The built-in Administrator on Windows; macOS and Linux not managed");
  assert.equal(accounts(policy({ windows_account: "itadmin", unix_account: "meshadmin" })), "“itadmin” on Windows, “meshadmin” on macOS and Linux");
  assert.deepEqual([1, 7, 14, 30, 35].map(everyText), ["Every day", "Every week", "Every 2 weeks", "Every 30 days", "Every 35 days"]);
});

test("moving a policy swaps it with its neighbour, never past the ends", () => {
  const policies = [{ id: "a" }, { id: "b" }, { id: "c" }];
  assert.deepEqual(moved(policies, "b", -1), ["b", "a", "c"]);
  assert.deepEqual(moved(policies, "b", 1), ["a", "c", "b"]);
  assert.deepEqual(moved(policies, "a", -1), ["a", "b", "c"]);
  assert.deepEqual(moved(policies, "c", 1), ["a", "b", "c"]);
});

test("a device's state is said when something needs saying", () => {
  assert.equal(stateText(status()), null);
  assert.match(stateText(status({ managed: false, unmanaged_reason: "no_policy", has_password: false })), /No policy covers/);
  assert.match(stateText(status({ managed: false, unmanaged_reason: "no_policy" })), /last password stays/);
  assert.match(stateText(status({ managed: false, unmanaged_reason: "no_account" })), /“Workstations”.*no macOS or Linux account/);
  assert.match(stateText(status({ pending: { rotation_id: "r", state: "sent", account: null, sent_at: 0 } })), /waiting/);
  assert.match(stateText(status({ pending: { rotation_id: "r", state: "unknown", account: null, sent_at: 0 } })), /either/);
  assert.match(stateText(status({ retry_at: 2000, last_error: "Access is denied." }), 1000), /failed: Access is denied/);
  assert.equal(stateText(status({ retry_at: 500, last_error: "Access is denied." }), 1000), null);
  assert.match(stateText(status({ has_password: false, account: null })), /first password/);
  assert.equal(accountName(status({ account: null })), "Administrator");
  assert.equal(accountName(status({ account: null, platform: "linux", policy_account: "meshadmin" })), "meshadmin");
  assert.equal(accountName(status({ account: "Admin" })), "Admin");
});

test("the policies page is for those who manage policies or reveal passwords, under Companies", () => {
  const account = (permissions) => ({ permissions, is_administrator: false });
  assert.equal(canView(account(["devices.view"]), "local-admin-passwords"), false);
  assert.equal(canView(account(["local_admin_passwords.reveal"]), "local-admin-passwords"), true);
  assert.equal(canView(account(["local_admin_passwords.manage"]), "local-admin-passwords"), true);
  assert.equal(navViewFor("local-admin-passwords"), "local-admin-passwords");
});

test("a revealed password of an account no longer managed isn't called a new one", () => {
  assert.equal(REVEALED_LABELS.current, "Password");
  assert.equal(REVEALED_LABELS.pending, "Unconfirmed new password");
  assert.equal(REVEALED_LABELS.former, "Last password");
});

test("the audit log words reveals, rotations and policy changes", () => {
  const event = (action, metadata = {}, target = { target_type: "agent", target_id: "d1" }) => ({ action, metadata, actor_user_id: "u1", ...target });
  assert.equal(eventLabel(event("local_admin_password.reveal", { in_doubt: false })), "Revealed a local admin password");
  assert.equal(eventLabel(event("local_admin_password.reveal", { in_doubt: true })), "Revealed a local admin password, and its unconfirmed new one");
  assert.equal(eventLabel(event("local_admin_password.rotate")), "Asked for a new local admin password");
  assert.equal(eventLabel(event("local_admin_password.dismiss")), "Dismissed the last password of an account no longer managed");
  assert.equal(targetLabel(event("local_admin_password.reveal", { device_name: "Desk" })), "Device: Desk");
  assert.equal(targetLabel(event("local_admin_password.reveal", { device_name: "Desk" }), new Map([["d1", "Desk 2"]])), "Device: Desk 2");
  const policyTarget = { target_type: "local_admin_policy", target_id: "p1" };
  assert.equal(eventLabel(event("local_admin_policy.update", { rotates_devices: true }, policyTarget)), "Changed a local admin password policy, giving its devices new passwords");
  assert.equal(eventLabel(event("local_admin_policy.update", { rotates_devices: false }, policyTarget)), "Changed a local admin password policy");
  assert.equal(targetLabel(event("local_admin_policy.create", { name: "Workstations" }, policyTarget)), "Local admin password policy: Workstations");
  assert.equal(targetLabel(event("local_admin_policy.reorder", { policy_ids: [] }, { target_type: "local_admin_policy", target_id: "order" })), "Local admin password policies");
  assert.equal(eventLabel(event("local_admin_policy.reorder")), "Reordered the local admin password policies");
});

test("the role editor groups the permissions", () => {
  const groups = groupPermissions([
    { name: "local_admin_passwords.reveal", description: "", reach: "company" },
    { name: "local_admin_passwords.manage", description: "", reach: "instance" },
  ]);
  assert.deepEqual(groups.map((group) => [group.label, group.items.length]), [["Local admin passwords", 2]]);
});
