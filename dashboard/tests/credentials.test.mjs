import assert from "node:assert/strict";
import test from "node:test";
import { eventLabel, targetLabel } from "../features/audit/model.ts";
import {
  credentialInput,
  nameProblem,
  nameTaken,
  passwordProblem,
  sortCredentials,
  usernameProblem,
} from "../features/credentials/model.ts";
import { groupPermissions } from "../features/roles/permissions.ts";

const credential = (id, name, owner = "company") => ({
  id, name, username: ".\\Administrator", owner,
  company_id: owner === "company" ? "c1" : null, device_id: owner === "device" ? "d1" : null,
  created_at: 0, updated_at: 0, updated_by: null,
});

test("a name has 1 to 80 characters, trimmed, without control characters", () => {
  assert.equal(nameProblem("Local admin"), null);
  assert.match(nameProblem("   "), /name/);
  assert.equal(nameProblem(` ${"a".repeat(80)} `), null);
  assert.match(nameProblem("a".repeat(81)), /80/);
  // Characters, not UTF-16 units: an emoji counts once.
  assert.equal(nameProblem("🔑".repeat(80)), null);
  assert.match(nameProblem("Local\tadmin"), /control/);
  assert.match(nameProblem("Local\u0085admin"), /control/);
});

test("a username fits a Windows prompt: 513 UTF-16 units, no control characters", () => {
  for (const username of [".\\Administrator", "CONTOSO\\admin", "admin@contoso.com"]) assert.equal(usernameProblem(username), null, username);
  assert.match(usernameProblem("  "), /username/);
  assert.equal(usernameProblem("a".repeat(513)), null);
  assert.match(usernameProblem("a".repeat(514)), /513/);
  // An emoji is two UTF-16 units.
  assert.match(usernameProblem("🔑".repeat(257)), /513/);
  assert.match(usernameProblem("a\u0000b"), /control/);
  assert.match(usernameProblem("a\u007fb"), /control/);
});

test("a password is not empty, has at most 256 UTF-16 units and no NUL", () => {
  assert.equal(passwordProblem(" p@ss word "), null);
  assert.match(passwordProblem(""), /password/);
  assert.equal(passwordProblem("x".repeat(256)), null);
  assert.match(passwordProblem("x".repeat(257)), /256/);
  assert.match(passwordProblem("🔑".repeat(129)), /256/);
  assert.match(passwordProblem("pass\u0000word"), /NUL/);
  assert.equal(passwordProblem("tab\there"), null, "other control characters are a password's business");
});

test("a draft becomes what the API takes, and a change can keep the password", () => {
  assert.deepEqual(credentialInput({ name: " Local admin ", username: " .\\Administrator ", password: " secret " }, false), {
    input: { name: "Local admin", username: ".\\Administrator", password: " secret " },
  });
  assert.match(credentialInput({ name: "Local admin", username: ".\\Administrator", password: "" }, false).problem, /password/);
  assert.deepEqual(credentialInput({ name: "Local admin", username: "CONTOSO\\admin", password: "" }, true), {
    input: { name: "Local admin", username: "CONTOSO\\admin" },
  }, "leaving the password out keeps it");
  assert.deepEqual(credentialInput({ name: "Local admin", username: "CONTOSO\\admin", password: "new" }, true), {
    input: { name: "Local admin", username: "CONTOSO\\admin", password: "new" },
  });
  assert.match(credentialInput({ name: "", username: "", password: "" }, false).problem, /name/, "the first problem is the name's");
  assert.match(credentialInput({ name: "x", username: "x", password: "x".repeat(257) }, true).problem, /256/);
});

test("names are unique per owner, ignoring case", () => {
  const list = [credential("1", "Local admin", "device"), credential("2", "Domain admin")];
  assert.equal(nameTaken(list, " local ADMIN ", "device"), true);
  assert.equal(nameTaken(list, "Local admin", "device", "1"), false, "its own name");
  assert.equal(nameTaken(list, "Domain admin", "device"), false, "the company's are another owner's");
  assert.equal(nameTaken(list, "domain admin", "company"), true);
});

test("a device lists its own credentials first, then its company's, each by name", () => {
  const sorted = sortCredentials([credential("1", "b"), credential("2", "Zed", "device"), credential("3", "A"), credential("4", "alpha", "device")]);
  assert.deepEqual(sorted.map((entry) => entry.id), ["4", "2", "3", "1"]);
});

test("the audit log names stored credentials, never their passwords", () => {
  assert.equal(eventLabel({ action: "credential.create", metadata: { name: "Local admin", username: ".\\Administrator", owner: "company" } }), "Added a stored credential: Local admin");
  assert.equal(eventLabel({ action: "credential.update", metadata: { name: "Local admin", password_changed: true } }), "Changed a stored credential: Local admin, with a new password");
  assert.equal(eventLabel({ action: "credential.update", metadata: { name: "Local admin", password_changed: false } }), "Changed a stored credential: Local admin");
  assert.equal(eventLabel({ action: "credential.delete", metadata: { name: "Local admin" } }), "Deleted a stored credential: Local admin");
  assert.equal(eventLabel({ action: "credential.fill", metadata: { name: "Local admin" } }), "Filled a stored credential into a Windows prompt: Local admin");
  assert.equal(
    targetLabel({ action: "credential.fill", target_type: "agent", target_id: "d1", metadata: { name: "Local admin" } }, new Map([["d1", "FRONT-DESK"]])),
    "Device: FRONT-DESK",
    "a fill's target is the device, not the credential",
  );
  assert.equal(
    targetLabel({ action: "credential.create", target_type: "company", target_id: "c1", metadata: { name: "Local admin", owner: "company", owner_name: "Acme" } }),
    "Company: Acme",
    "a credential's events are on its owner",
  );
  assert.equal(
    targetLabel({ action: "credential.fill", target_type: "agent", target_id: "d1", metadata: { name: "Local admin", owner: "company", owner_name: "Acme" } }),
    "Device: d1",
  );
});

test("the role editor groups the credential permissions together", () => {
  const groups = groupPermissions([
    { name: "custom_fields.reveal", reach: "company" },
    { name: "credentials.manage", reach: "company" },
    { name: "credentials.use", reach: "company" },
  ]);
  assert.deepEqual(groups.map((group) => [group.label, group.items.map((item) => item.name)]), [
    ["Custom fields", ["custom_fields.reveal"]],
    ["Stored credentials", ["credentials.manage", "credentials.use"]],
  ]);
});
