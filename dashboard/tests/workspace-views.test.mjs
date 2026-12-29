import assert from "node:assert/strict";
import test from "node:test";
import { NAV_SECTIONS, VIEWS, VIEW_LIST, VIEW_PATHS, canView, groupViews, homeView, navViewFor, tabLabel, viewForPath } from "../features/workspace/views.ts";

const account = (permissions, is_administrator = false) => ({ permissions, is_administrator });

test("maps each workspace route to its view", () => {
  assert.equal(viewForPath("/"), "devices");
  assert.equal(viewForPath("/settings"), "settings");
  assert.equal(viewForPath("/roles"), "roles");
  assert.equal(viewForPath("/audit"), "audit");
  for (const [view, path] of Object.entries(VIEW_PATHS)) {
    assert.equal(viewForPath(path), view);
    assert.ok(VIEWS[view].title);
  }
});

test("the server's settings open to their own permission", () => {
  assert.equal(viewForPath("/server"), "server");
  assert.equal(canView(account(["server.manage"]), "server"), true);
  assert.equal(canView(account(["settings.manage", "backups.manage"]), "server"), false);
});

test("ignores a trailing slash", () => {
  assert.equal(viewForPath("/settings/"), "settings");
  assert.equal(viewForPath("/users//"), "users");
  assert.equal(viewForPath("//"), "devices");
});

test("unknown paths have no view", () => {
  assert.equal(viewForPath("/unknown"), null);
  assert.equal(viewForPath("/settings/extra"), null);
  assert.equal(viewForPath(""), "devices");
  assert.equal(viewForPath(null), "devices");
});

test("pages open to the permissions that use them", () => {
  const technician = account(["devices.view", "sessions.connect", "scripts.run"]);
  assert.equal(canView(technician, "devices"), true);
  assert.equal(canView(technician, "toolbox"), true);
  for (const view of ["users", "roles", "authentication", "settings", "audit"]) assert.equal(canView(technician, view), false, view);
  assert.equal(canView(technician, "account"), true);
  assert.equal(canView(account(["files.manage_shared"]), "toolbox"), true);
  assert.equal(canView(account(["audit.view"]), "audit"), true);
  assert.equal(canView(technician, "software"), true);
  assert.equal(canView(account(["audit.view"]), "software"), false);
  assert.equal(viewForPath("/software"), "software");
  assert.equal(canView(technician, "security"), true);
  assert.equal(canView(account(["audit.view"]), "security"), false);
  assert.equal(viewForPath("/security"), "security");
  assert.equal(canView(technician, "tags"), true);
  assert.equal(canView(account(["audit.view"]), "tags"), false);
  assert.equal(viewForPath("/tags"), "tags");
  // Email settings are for administrators only, on the Authentication page.
  assert.equal(canView(account([], true), "authentication"), true);
  // So is every user's API tokens, for whoever manages them.
  assert.equal(canView(account(["api_tokens.manage"]), "authentication"), true);
  assert.equal(canView(null, "account"), false);
});

test("the file browser opens to files.browse and sits under Devices", () => {
  assert.equal(viewForPath("/files"), "files");
  assert.equal(canView(account(["devices.view", "files.browse"]), "files"), true);
  assert.equal(canView(account(["devices.view", "files.manage"]), "files"), false);
  assert.equal(navViewFor("files"), "devices");
  assert.equal(viewForPath("/tools"), "tools");
  assert.equal(canView(account(["devices.view", "tools.services.view"]), "tools"), true);
  assert.equal(canView(account(["devices.view", "tools.processes.manage"]), "tools"), false);
  assert.equal(navViewFor("tools"), "devices");
});

test("the terminal page opens to either terminal permission and sits under Devices", () => {
  assert.equal(viewForPath("/terminal"), "terminal");
  assert.equal(canView(account(["devices.view", "terminal.connect"]), "terminal"), true);
  assert.equal(canView(account(["devices.view", "terminal.connect_system"]), "terminal"), true);
  assert.equal(canView(account(["devices.view", "scripts.run"]), "terminal"), false);
  assert.equal(navViewFor("terminal"), "devices");
  // It needs a device, so nobody lands on it.
  assert.equal(homeView(account(["terminal.connect"])), "account");
});

test("the browser viewer opens to either connect permission and sits under Devices", () => {
  assert.equal(viewForPath("/remote"), "remote");
  assert.equal(canView(account(["devices.view", "sessions.connect"]), "remote"), true);
  assert.equal(canView(account(["devices.view", "sessions.connect_background"]), "remote"), true);
  assert.equal(canView(account(["devices.view", "terminal.connect"]), "remote"), false);
  assert.equal(navViewFor("remote"), "devices");
  assert.equal(homeView(account(["sessions.connect"])), "account");
});

test("users land on Devices, or their first page without it", () => {
  assert.equal(homeView(account(["devices.view"])), "devices");
  assert.equal(homeView(account(["users.manage", "audit.view"])), "users");
  assert.equal(homeView(account([])), "account");
});

test("the Alerts area opens to who may see alerts, and its channels to who manages them", () => {
  const responder = account(["devices.view", "alerts.view", "alerts.respond"]);
  assert.equal(canView(responder, "alerts"), true);
  assert.equal(canView(responder, "alert-rules"), true);
  assert.equal(canView(responder, "notification-channels"), false);
  assert.equal(canView(account(["alerts.manage"]), "notification-channels"), true);
  assert.equal(canView(account(["devices.view"]), "alerts"), false);
  assert.equal(homeView(account(["alerts.view"])), "alerts");
  assert.equal(viewForPath("/alert-rules"), "alert-rules");
  assert.equal(navViewFor("alert-rules"), "alerts");
  assert.equal(navViewFor("tags"), "tags");
  assert.equal(navViewFor("notification-channels"), "alerts");
  assert.equal(navViewFor("device"), "devices");
  assert.equal(navViewFor("users"), "users");
});

test("every page can be reached: from the sidebar, its parent, its group or the account menu", () => {
  const listed = NAV_SECTIONS.flatMap((section) => section.views);
  assert.equal(new Set(listed).size, listed.length, "no page is listed twice");
  for (const view of listed) assert.ok(VIEWS[view], view);
  for (const view of VIEW_LIST) {
    if (view === "account") continue;
    const entry = navViewFor(view);
    assert.ok(listed.includes(entry), `${view} lights up ${entry}, which the sidebar lists`);
    // A page under another is never in the sidebar itself.
    if (entry !== view) assert.ok(!listed.includes(view), view);
  }
});

test("pages in a group show as tabs, in the registry's order", () => {
  assert.deepEqual(groupViews("alerts"), ["alerts", "alert-rules", "notification-channels"]);
  assert.deepEqual(groupViews("notification-channels"), groupViews("alerts"));
  assert.deepEqual(groupViews("devices"), []);
  assert.equal(tabLabel("alerts"), "Alerts");
  assert.equal(tabLabel("alert-rules"), "Rules");
  assert.equal(tabLabel("notification-channels"), "Channels");
  // The group is named for its first page, which the sidebar lists.
  for (const view of VIEW_LIST) {
    const group = VIEWS[view].group;
    if (group) assert.equal(groupViews(view)[0], group, view);
  }
});

test("Quick Support opens to who gives codes or ends others' sessions", () => {
  assert.equal(viewForPath("/quick-support"), "quick-support");
  assert.equal(canView(account(["sessions.quick_support"]), "quick-support"), true);
  assert.equal(canView(account(["sessions.quick_support"]), "support-remote"), true);
  assert.equal(canView(account(["sessions.quick_support"]), "remote"), false);
  assert.equal(navViewFor("support-remote"), "quick-support");
  assert.equal(canView(account(["sessions.close_any"]), "quick-support"), true);
  assert.equal(canView(account(["devices.view", "sessions.connect"]), "quick-support"), false);
  // The public page is not one of the workspace's.
  assert.equal(viewForPath("/support"), null);
});
