import assert from "node:assert/strict";
import test from "node:test";
import { actionLabel, isTrayUrl, itemDraft, itemInput, settingsInput, settingsProblem, settingsSummary } from "../features/tray/model.ts";

test("links open web pages, email and calls only", () => {
  for (const url of ["https://help.example.com/new?a=1#b", "HTTP://localhost:8080", "https://[::1]/", "mailto:help@example.com?subject=Hi", "tel:+4412345"]) assert.equal(isTrayUrl(url), true, url);
  for (const url of ["", "help.example.com", "https:", "https://", "https:///etc/passwd", "file:///C:/cmd.exe", "C:\\cmd.exe", "\\\\server\\share", "javascript:alert(1)", "ms-settings:display", "https://a b", "https://a\"b", "https://a.example/\n", "mailto:", "mailto:/x", "tel:"]) assert.equal(isTrayUrl(url), false, url);
});

const settings = { help_requests: true, screenshots: true, show_device: true, links: [], channel_ids: [] };

test("settings need a name and an address for each link", () => {
  assert.equal(settingsProblem(settings), null);
  assert.equal(settingsProblem({ links: [{ label: " Help ", url: " https://help.example.com " }] }), null);
  assert.match(settingsProblem({ links: [{ label: " ", url: "https://help.example.com" }] }), /name/);
  assert.match(settingsProblem({ links: [{ label: "Help", url: "cmd.exe" }] }), /address/);
  assert.match(settingsProblem({ links: Array(11).fill({ label: "Help", url: "tel:1" }) }), /up to 10/);
  // What the server takes and nothing more, as from a company's saved ones.
  assert.deepEqual(settingsInput({ ...settings, company_id: "a", updated_at: 1, links: [{ label: " Help ", url: " tel:1 " }] }), { ...settings, links: [{ label: "Help", url: "tel:1" }] });
});

test("settings are summed up", () => {
  assert.equal(settingsSummary(settings), "Request help, with a screenshot, the device’s name and address");
  assert.equal(settingsSummary({ ...settings, help_requests: false, links: [{ label: "a", url: "tel:1" }] }), "The device’s name and address, 1 link");
  assert.equal(settingsSummary({ ...settings, help_requests: false, show_device: false }), "Only self-service items");
});

const script = { parameters: [{ name: "size", kind: "number", required: true }] };

test("an item runs a script with checked parameters", () => {
  const draft = { ...itemDraft(null), name: " Clean up ", scriptId: "s", parameters: { size: " 5 ", other: "x" } };
  assert.deepEqual(itemInput(draft, script), {
    input: {
      name: "Clean up",
      description: "",
      enabled: true,
      action: { kind: "script", script_id: "s", run_as: "user", parameters: { size: "5" } },
      target: "all",
      company_ids: [],
      tag_ids: [],
      tag_match: "any",
    },
  });
  assert.match(itemInput({ ...draft, parameters: { size: "big" } }, script).problem, /number/);
  assert.match(itemInput(draft, undefined).problem, /script/);
  assert.match(itemInput(draft, { parameters: [{ name: "key", kind: "secret", required: true }] }).problem, /secret/);
  assert.match(itemInput({ ...draft, name: "" }, script).problem, /Name/);
  assert.match(itemInput({ ...draft, name: "a\nb" }, script).problem, /one line/);
  assert.match(itemInput({ ...draft, target: "companies" }, script).problem, /company/);
  assert.match(itemInput({ ...draft, target: "tags" }, script).problem, /tag/);
});

test("an item installs an application, and edits as it was saved", () => {
  const item = { id: "i", name: "Paint", description: "", enabled: false, action: { kind: "application", application_id: "a" }, action_name: "Krita", target: "tags", company_ids: [], tag_ids: ["t"], tag_match: "all", target_names: "Art", owner: "Ada", problem: null };
  assert.deepEqual(itemInput(itemDraft(item), undefined).input, { name: "Paint", description: "", enabled: false, action: item.action, target: "tags", company_ids: [], tag_ids: ["t"], tag_match: "all" });
  assert.match(itemInput(itemDraft(null, "application"), undefined).problem, /Name/);
  assert.equal(actionLabel(item), "Installs Krita");
  assert.equal(actionLabel({ action: { kind: "script", script_id: "s", run_as: "system", parameters: {} }, action_name: null }), "Runs a deleted script as the system account");
});
