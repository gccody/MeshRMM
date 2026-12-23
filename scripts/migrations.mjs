// Holds the server's database migrations to the promise in
// docs/self-hosting.md: from 1.0.0 on, each release migrates the database of
// the one before it.
//
//   node scripts/migrations.mjs base
//     Prints the tag of the newest release from 1.0.0 on, whose databases this
//     checkout must upgrade, or nothing before 1.0.0.
//   node scripts/migrations.mjs check
//     Fails if a migration that release shipped has changed or is gone, or if
//     a new one doesn't come after all of its. A server refuses to start on a
//     database whose applied migrations differ from its own.
//
// Both read the release's tag from the `origin` remote, since CI's checkouts
// have no tags.
import { execFileSync } from "node:child_process";
import { readdir, readFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { compareVersions } from "./release-config.mjs";

const repositoryRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const MIGRATIONS = "server/migrations";
const BACKENDS = ["postgres", "sqlite"];
const FIRST_PROMISED = "1.0.0";

// The newest of `tags` whose databases must keep working, or null.
export function upgradeBase(tags) {
  const versions = tags
    .filter((tag) => /^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(tag))
    .map((tag) => tag.slice(1))
    .filter((version) => compareVersions(version, FIRST_PROMISED) >= 0)
    .sort(compareVersions);
  return versions.length > 0 ? `v${versions.at(-1)}` : null;
}

function versionOf(path) {
  const match = /^(\d+)_[^/]+\.sql$/.exec(path.split("/").at(-1));
  return match ? BigInt(match[1]) : null;
}

// What is wrong with the `current` migrations after a release that shipped
// `released`. Both map paths such as `sqlite/0001_initial.sql` to contents.
export function migrationProblems(released, current) {
  const problems = [];
  for (const [path, contents] of released) {
    if (!current.has(path)) {
      problems.push(`${path} was released and is gone`);
    } else if (!current.get(path).equals(contents)) {
      problems.push(`${path} was released and has changed; put the change in a new migration`);
    }
  }
  for (const backend of BACKENDS) {
    const newest = [...released.keys()]
      .filter((path) => path.startsWith(`${backend}/`))
      .map(versionOf)
      .reduce((left, right) => (right !== null && right > left ? right : left), 0n);
    for (const path of current.keys()) {
      if (!path.startsWith(`${backend}/`) || released.has(path)) continue;
      const version = versionOf(path);
      if (version === null) {
        problems.push(`${path} isn't named <number>_<name>.sql`);
      } else if (version <= newest) {
        problems.push(`${path} must have a number above ${newest}, the last one released`);
      }
    }
  }
  return problems;
}

function git(...args) {
  return execFileSync("git", args, {
    cwd: repositoryRoot,
    maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "inherit"],
  });
}

function findBase() {
  // Annotated tags are listed a second time as `<tag>^{}`, which --refs omits.
  const listed = git("ls-remote", "--refs", "--tags", "origin", "v*").toString();
  return upgradeBase(
    listed
      .split("\n")
      .filter(Boolean)
      .map((line) => line.split("\t")[1].replace("refs/tags/", "")),
  );
}

function releasedMigrations(tag) {
  git("fetch", "--quiet", "--no-tags", "--depth=1", "origin", `refs/tags/${tag}`);
  const commit = git("rev-parse", "FETCH_HEAD^{commit}").toString().trim();
  const paths = git("ls-tree", "-r", "-z", "--name-only", commit, `${MIGRATIONS}/`)
    .toString()
    .split("\0")
    .filter(Boolean);
  if (paths.length === 0) throw new Error(`${tag} has no ${MIGRATIONS}`);
  return new Map(
    paths.map((path) => [path.slice(MIGRATIONS.length + 1), git("show", `${commit}:${path}`)]),
  );
}

async function currentMigrations() {
  const migrations = new Map();
  for (const backend of BACKENDS) {
    for (const file of (await readdir(join(repositoryRoot, MIGRATIONS, backend))).sort()) {
      migrations.set(
        `${backend}/${file}`,
        await readFile(join(repositoryRoot, MIGRATIONS, backend, file)),
      );
    }
  }
  return migrations;
}

async function main() {
  const [command, ...rest] = process.argv.slice(2);
  if (rest.length > 0 || !["base", "check"].includes(command)) {
    throw new Error("usage: node scripts/migrations.mjs <base|check>");
  }
  const tag = findBase();
  if (command === "base") {
    if (tag) console.log(tag);
    return;
  }
  if (!tag) {
    console.log(`No release from ${FIRST_PROMISED} on yet, so migrations may still change.`);
    return;
  }
  const problems = migrationProblems(releasedMigrations(tag), await currentMigrations());
  if (problems.length > 0) {
    for (const problem of problems) console.error(`${MIGRATIONS}/${problem}`);
    console.error(`Databases of ${tag} could not be upgraded.`);
    process.exitCode = 1;
    return;
  }
  console.log(`The migrations continue those of ${tag}.`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main();
}
