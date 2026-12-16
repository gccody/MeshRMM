import assert from "node:assert/strict";
import test from "node:test";
import { fitColumns, parseColumnList } from "../lib/columns.ts";

const COLUMNS = [
  { id: "company", min: 120, priority: 8, initial: true },
  { id: "os", min: 150, priority: 6, initial: true },
  { id: "cpu", min: 96, priority: 7, initial: true },
  { id: "serial", min: 110, priority: 1, initial: false },
];
const ids = (columns) => columns.map((column) => column.id);

test("shows every chosen column that fits, in the registry's order", () => {
  assert.deepEqual(ids(fitColumns(COLUMNS, ["serial", "cpu", "company"], 10_000)), ["company", "cpu", "serial"]);
  assert.deepEqual(ids(fitColumns(COLUMNS, [], 10_000)), []);
  assert.deepEqual(ids(fitColumns(COLUMNS, ["company", "os"], -40)), []);
});

test("leaves out the lowest priorities first when there isn't room", () => {
  const chosen = ["company", "os", "cpu", "serial"];
  assert.deepEqual(ids(fitColumns(COLUMNS, chosen, 120 + 96 + 150)), ["company", "os", "cpu"]);
  assert.deepEqual(ids(fitColumns(COLUMNS, chosen, 120 + 96)), ["company", "cpu"]);
  // The operating system doesn't fit beside them, but the narrower serial number does.
  assert.deepEqual(ids(fitColumns(COLUMNS, chosen, 120 + 96 + 110)), ["company", "cpu", "serial"]);
  assert.deepEqual(ids(fitColumns(COLUMNS, chosen, 119)), ["cpu"]);
});

test("reads the stored columns, dropping unknown ones, or starts from the initial ones", () => {
  assert.equal(parseColumnList(null, COLUMNS), "company,os,cpu");
  assert.equal(parseColumnList("", COLUMNS), "");
  assert.equal(parseColumnList("serial,gone,company,company", COLUMNS), "company,serial");
});
