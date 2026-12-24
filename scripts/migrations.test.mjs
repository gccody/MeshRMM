import assert from "node:assert/strict";
import test from "node:test";

import { migrationProblems, upgradeBase } from "./migrations.mjs";

const migrations = (files) =>
  new Map(Object.entries(files).map(([path, contents]) => [path, Buffer.from(contents)]));

const RELEASED = migrations({
  "postgres/0001_initial.sql": "CREATE TABLE a (id BIGINT);",
  "postgres/0002_more.sql": "CREATE TABLE b (id BIGINT);",
  "sqlite/0001_initial.sql": "CREATE TABLE a (id INTEGER);",
  "sqlite/0002_more.sql": "CREATE TABLE b (id INTEGER);",
});

test("only releases from 0.8.1 on must be upgraded, and the newest one counts", () => {
  assert.equal(upgradeBase([]), null);
  assert.equal(upgradeBase(["v0.7.0", "v0.8.0", "v0.8.1-rc.1", "nightly"]), null);
  assert.equal(upgradeBase(["v0.8.0", "v0.8.1"]), "v0.8.1");
  assert.equal(upgradeBase(["v0.8.1", "v0.10.0", "v0.9.0"]), "v0.10.0");
  assert.equal(upgradeBase(["v1.10.0", "v1.9.0", "v1.0.0", "v0.7.0", "version"]), "v1.10.0");
});

test("released migrations stay as they are and new ones follow them", () => {
  assert.deepEqual(migrationProblems(RELEASED, RELEASED), []);
  const next = new Map([
    ...RELEASED,
    ...migrations({ "postgres/0003_next.sql": "", "sqlite/0003_next.sql": "" }),
  ]);
  assert.deepEqual(migrationProblems(RELEASED, next), []);
});

test("a changed, removed or renamed migration is refused", () => {
  const changed = new Map([
    ...RELEASED,
    ...migrations({ "sqlite/0001_initial.sql": "CREATE TABLE a (id INTEGER); " }),
  ]);
  assert.match(migrationProblems(RELEASED, changed).join("\n"), /^sqlite\/0001_initial.sql .* has changed/);

  const renamed = new Map(RELEASED);
  renamed.delete("postgres/0002_more.sql");
  renamed.set("postgres/0002_other.sql", RELEASED.get("postgres/0002_more.sql"));
  const problems = migrationProblems(RELEASED, renamed);
  assert.equal(problems.length, 2);
  assert.match(problems[0], /^postgres\/0002_more.sql was released and is gone/);
  assert.match(problems[1], /^postgres\/0002_other.sql must have a number above 2/);
});

test("a new migration can't be slipped in before a released one, or go unnumbered", () => {
  const current = new Map([
    ...RELEASED,
    ...migrations({ "sqlite/0000_before.sql": "", "sqlite/later.sql": "" }),
  ]);
  const problems = migrationProblems(RELEASED, current);
  assert.equal(problems.length, 2);
  assert.match(problems[0], /number above 2/);
  assert.match(problems[1], /isn't named/);
});
