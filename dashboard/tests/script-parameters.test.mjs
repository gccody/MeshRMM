import assert from "node:assert/strict";
import test from "node:test";
import {
  emptyParameterDraft,
  parameterDraft,
  parameterDraftsProblem,
  parameterFromDraft,
  parameterValuesBody,
  parameterValuesProblem,
  parameterVariable,
  variableReference,
} from "../features/toolbox/parameters.ts";

const draft = (change) => ({ ...emptyParameterDraft(), name: "days", ...change });

test("declarations follow the server's rules", () => {
  assert.equal(parameterDraftsProblem([]), null);
  assert.equal(parameterDraftsProblem([draft({ kind: "number", default: " 30 " })]), null);
  const problems = [
    [draft({ name: "Days" })],
    [draft({ name: "1st" })],
    [draft({}), draft({})],
    [draft({ label: "x".repeat(81) })],
    [draft({ kind: "choice", optionsText: " \n " })],
    [draft({ kind: "choice", optionsText: "quick\nquick" })],
    [draft({ kind: "choice", optionsText: "quick\nfull", default: "partial" })],
    [draft({ kind: "number", default: "ten" })],
    [draft({ kind: "number", default: "1e9" })],
    Array.from({ length: 21 }, (_, index) => draft({ name: `p${index}` })),
  ];
  for (const drafts of problems) assert.ok(parameterDraftsProblem(drafts), JSON.stringify(drafts[0]));
  assert.equal(parameterDraftsProblem([draft({ kind: "secret", default: "ignored" })]), null, "a secret's default is dropped, not refused");
});

test("drafts save as the server's parameters and load back", () => {
  const choice = draft({ name: "mode", label: " Scan mode ", kind: "choice", optionsText: " quick \n\nfull ", default: "full", required: true, description: " How deep " });
  const saved = parameterFromDraft(choice);
  assert.deepEqual(saved, { name: "mode", label: "Scan mode", kind: "choice", options: ["quick", "full"], default: "full", required: true, description: "How deep" });
  assert.deepEqual(parameterFromDraft(parameterDraft(saved)), saved);
  assert.deepEqual(parameterFromDraft(draft({ kind: "secret", default: "hunter2" })), { name: "days", kind: "secret", required: false });
});

test("values are checked with defaults, and saved automation keeps no secrets", () => {
  const parameters = [
    { name: "days", kind: "number", default: "30", required: true },
    { name: "mode", kind: "choice", options: ["quick", "full"], required: true, label: "Scan mode" },
    { name: "password", kind: "secret", required: false },
    { name: "verbose", kind: "boolean", required: false },
  ];
  assert.equal(parameterValuesProblem(parameters, {}), "Give a value for \u201cScan mode\u201d.");
  assert.equal(parameterValuesProblem(parameters, { mode: "full" }), null);
  assert.match(parameterValuesProblem(parameters, { mode: "partial" }), /options/);
  assert.match(parameterValuesProblem(parameters, { mode: "full", days: "x" }), /number/);
  assert.match(parameterValuesProblem(parameters, { mode: "full", verbose: "maybe" }), /yes or no/);
  assert.deepEqual(
    parameterValuesBody(parameters, { mode: " full ", days: "", password: "hunter2", other: "x" }),
    { mode: "full", password: "hunter2" },
  );
  assert.deepEqual(parameterValuesBody(parameters, { mode: "full", password: "hunter2" }, true), { mode: "full" });
  const requiredSecret = [{ name: "key", kind: "secret", required: true }];
  assert.equal(parameterValuesProblem(requiredSecret, { key: "x" }), null);
  assert.match(parameterValuesProblem(requiredSecret, {}, true), /secret custom field/);
});

test("the editor shows how each interpreter reads a parameter", () => {
  assert.equal(parameterVariable("target_folder"), "MESHRMM_PARAM_TARGET_FOLDER");
  assert.equal(variableReference("powershell", "days"), "$env:MESHRMM_PARAM_DAYS");
  assert.equal(variableReference("cmd", "days"), "%MESHRMM_PARAM_DAYS%");
  assert.equal(variableReference("shell", "days"), "\"$MESHRMM_PARAM_DAYS\"");
});
