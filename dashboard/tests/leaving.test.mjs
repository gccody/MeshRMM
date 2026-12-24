import assert from "node:assert/strict";
import test from "node:test";
import { leavesDevicePage } from "../lib/leaving.ts";

test("another page or device leaves a device's page; another folder doesn't", () => {
  const files = { pathname: "/files", search: "?id=a&path=%2Fhome&as=user" };
  assert.equal(leavesDevicePage(files, { pathname: "/files", search: "?id=a&path=%2Fetc&as=system" }), false);
  assert.equal(leavesDevicePage(files, { pathname: "/files", search: "?id=b&path=%2Fhome&as=user" }), true);
  assert.equal(leavesDevicePage(files, { pathname: "/device", search: "?id=a" }), true);
  assert.equal(leavesDevicePage(files, { pathname: "/", search: "" }), true);
});
