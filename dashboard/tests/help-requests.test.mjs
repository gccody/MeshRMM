import assert from "node:assert/strict";
import test from "node:test";
import { applyRequest, approval, excerpt, parseHelpEvent, queueOrder, waiting } from "../features/help-requests/model.ts";
import { remotePagePath } from "../features/remote/links.ts";
import { canView, homeView } from "../features/workspace/views.ts";

const HOUR = 3_600_000;
const request = (id, change = {}) => ({
  id,
  device_id: "device",
  device_name: "PC",
  company_id: null,
  company_name: null,
  user_name: "PC\\ada",
  message: "The printer is on fire",
  status: "open",
  has_screenshot: false,
  asked_at: 1_000,
  received_at: 1_000,
  approval_until: 1_000 + 8 * HOUR,
  claimed_by_user_id: null,
  claimed_by: null,
  claimed_at: null,
  closed_by: null,
  ended_at: null,
  ...change,
});

test("reads help request events and nothing else", () => {
  const event = { type: "help_request", request: request("a") };
  assert.deepEqual(parseHelpEvent(event), event);
  assert.deepEqual(parseHelpEvent({ type: "help_requests_resync" }), { type: "help_requests_resync" });
  for (const other of [null, "help_request", {}, { type: "job_update" }, { type: "help_request" }, { type: "help_request", request: request("a", { status: "constructor" }) }]) {
    assert.equal(parseHelpEvent(other), null);
  }
});

test("a changed request moves between the queue and the ended ones", () => {
  const queue = [request("b", { received_at: 2_000 }), request("a")];
  const claimed = request("a", { status: "claimed" });
  assert.deepEqual(applyRequest(queue, claimed, false).map(({ id, status }) => [id, status]), [["b", "open"], ["a", "claimed"]]);
  const closed = request("a", { status: "closed" });
  assert.deepEqual(applyRequest(queue, closed, false).map(({ id }) => id), ["b"]);
  assert.deepEqual(applyRequest([], closed, true), [closed]);
  assert.deepEqual(applyRequest([closed], request("a"), true), []);
});

test("the longest waiting request comes first, and claimed ones after", () => {
  const queue = [request("new", { asked_at: 3 }), request("claimed", { asked_at: 1, status: "claimed" }), request("old", { asked_at: 2 })];
  assert.deepEqual(queueOrder(queue).map(({ id }) => id), ["old", "new", "claimed"]);
  assert.equal(waiting(queue), 2);
});

test("only the technician who claimed a request connects without asking, for a time", () => {
  const claimed = request("a", { status: "claimed", claimed_by_user_id: "me" });
  assert.equal(approval(claimed, "me", 2_000), "given");
  assert.equal(approval(claimed, "me", claimed.approval_until), "expired");
  assert.equal(approval(claimed, "you", 2_000), "none");
  assert.equal(approval(request("a"), "me", 2_000), "none");
  assert.equal(approval({ ...claimed, status: "closed" }, "me", 2_000), "none");
});

test("the browser viewer's address carries the request it answers", () => {
  assert.equal(remotePagePath("pc", false, "a b"), "/remote?id=pc&request=a%20b");
  assert.equal(remotePagePath("pc"), "/remote?id=pc");
});

test("a message is shortened to one line", () => {
  assert.equal(excerpt(" The printer\n\nis on fire "), "The printer is on fire");
  assert.equal(excerpt("a".repeat(200), 10), `${"a".repeat(9)}…`);
});

test("each page opens to its permission", () => {
  const account = (...permissions) => ({ permissions, is_administrator: false });
  assert.equal(canView(account("help_requests.view"), "help-requests"), true);
  assert.equal(canView(account("help_requests.respond"), "help-requests"), false);
  assert.equal(canView(account("tray.manage"), "tray"), true);
  assert.equal(canView(account("help_requests.view"), "tray"), false);
  assert.equal(homeView(account("help_requests.view")), "help-requests");
});
