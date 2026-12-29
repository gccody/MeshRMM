import assert from "node:assert/strict";
import test from "node:test";
import { jobOutcome, OUTCOMES } from "../features/automation/model.ts";
import { runTarget } from "../features/automation/run-target.ts";
import { selectionScope } from "../features/device-picker/scope.ts";
import { followPosition, ListPlace } from "../lib/list-history.ts";

const companies = [{ id: "a", name: "Acme" }, { id: "b", name: "Beta" }];
const devices = [
  { id: "1", company_id: "a", name: "Desk" },
  { id: "2", company_id: "b", name: "Desk" },
  { id: "3", company_id: null, name: "Desk" },
];

test("the review counts devices even when matching names are hidden by a page or filter", () => {
  const scope = selectionScope(devices, companies, new Set(["1", "unselected"]));
  assert.equal(scope.summary, "2 companies and 1 with no company");
  assert.deepEqual([...scope.hidden], ["2", "3"]);
  assert.deepEqual(devices.filter((d) => !scope.hidden.has(d.id)), [devices[0]]);
  assert.deepEqual(devices.map(scope.companyName), ["Acme", "Beta", "No company"]);
  assert.equal(selectionScope(devices.slice(0, 1), companies).summary, "Acme");
  assert.equal(selectionScope(devices.slice(0, 1), []).summary, "Unknown company");
  assert.equal(selectionScope(devices.slice(-1), []).summary, "No company");
  assert.equal(selectionScope(devices, companies, new Set()).hidden.size, 3);
  assert.equal(selectionScope(devices, companies).hidden.size, 0);
});

test("a 10,000-device selection can be reviewed against a single page", () => {
  const fleet = Array.from({ length: 10_000 }, (_, id) => ({ ...devices[id % 2], id: String(id) }));
  const scope = selectionScope(fleet, companies, new Set(fleet.slice(-100).map((d) => d.id)));
  assert.equal(scope.hidden.size, 9900);
  assert.equal(scope.summary, "2 companies");
});

test("only valid outcomes become job filters when returning to a job", () => {
  for (const outcome of OUTCOMES) assert.equal(jobOutcome(new URLSearchParams({ outcome })), outcome);
  for (const query of ["", "outcome=all", "outcome=__proto__", "outcome=no-such-filter"]) {
    assert.equal(jobOutcome(new URLSearchParams(query)), null);
  }
});

test("the exact result of an alert or job is captured at click time, within the viewer's permissions", () => {
  const row = { device_id: "d", device_name: "Desk" };
  for (const [field, kind, permission] of [
    ["run_id", "script", "scripts.run"],
    ["script_run_id", "script", "audit.view"],
    ["run_id", "script", "automation.manage"],
    ["application_run_id", "applications", "applications.view"],
    ["update_run_id", "updates", "updates.view"],
  ]) {
    const source = { ...row, [field]: "exact" };
    assert.equal(runTarget(source, () => false), null);
    const target = runTarget(source, (name) => name === permission);
    source[field] = "newer";
    assert.deepEqual(target, { kind, id: "exact", deviceId: "d", deviceName: "Desk" });
  }
  assert.equal(runTarget({ ...row, application_run_id: null }, () => true), null);
  assert.equal(runTarget({ ...row, script_run_id: "x", device_name: null }, () => true).deviceName, "Deleted device");
});

test("a late page restores scroll once, then yields to the technician", (t) => {
  const win = new EventTarget();
  let limit = 50;
  let resize;
  Object.assign(win, {
    scrollY: 0, setTimeout, clearTimeout,
    scrollTo({ top }) {
      win.scrollY = Math.min(limit, top);
      win.dispatchEvent(new Event("scroll"));
    },
  });
  globalThis.window = win;
  globalThis.document = { body: {} };
  globalThis.ResizeObserver = class {
    constructor(callback) { resize = callback; }
    observe() {}
    disconnect() { resize = undefined; }
  };
  t.after(() => {
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.ResizeObserver;
  });
  const place = new ListPlace();
  place.remember(6000);
  const stop = followPosition(place, false);
  assert.equal(win.scrollY, 50);
  assert.equal(place.top, 6000);
  limit = 8000;
  resize();
  assert.equal(win.scrollY, 6000);
  assert.equal(resize, undefined);
  win.scrollTo({ top: 300 });
  assert.equal(place.top, 300);
  stop();
  limit = 100;
  const leave = followPosition(place, false);
  const queued = resize;
  win.dispatchEvent(new Event("wheel"));
  assert.equal(resize, undefined);
  win.scrollTo({ top: 20 });
  queued();
  assert.equal(win.scrollY, 20);
  assert.equal(place.top, 20);
  leave();
  win.scrollTo({ top: 90 });
  assert.equal(place.top, 20);
  followPosition(new ListPlace(), true)();
  assert.equal(win.scrollY, 0);
});
