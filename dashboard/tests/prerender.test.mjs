// Checks the pages `npm run build` prerenders into dist/, which the server
// embeds. Run after a build (`npm test` builds first).
import assert from "node:assert/strict";
import { readFile, readdir } from "node:fs/promises";
import test from "node:test";
import { NOT_FOUND_TITLE, PAGES } from "../src/pages.ts";

const dist = new URL("../dist/", import.meta.url);
const page = (path) => readFile(new URL(path === "/" ? "index.html" : `${path.slice(1)}/index.html`, dist), "utf8");

test("every page is prerendered with its title", async () => {
  for (const { path, title } of PAGES) {
    const html = await page(path);
    assert.ok(html.includes(`<title>${title} · MeshRMM</title>`), path);
    assert.ok(html.includes('<div id="root"><div class="app-root">'), `${path} has its rendered app`);
  }
  const notFound = await readFile(new URL("404.html", dist), "utf8");
  assert.ok(notFound.includes(`<title>${NOT_FOUND_TITLE} · MeshRMM</title>`));
  assert.ok(notFound.includes(`<h1 id="auth-title">${NOT_FOUND_TITLE}</h1>`));
});

// The server's Content-Security-Policy is default-src 'self' with no
// 'unsafe-inline', so prerendered HTML may not carry inline scripts or styles.
test("pages need nothing the Content-Security-Policy forbids", async () => {
  for (const path of [...PAGES.map((entry) => entry.path), "/404"]) {
    const html = path === "/404" ? await readFile(new URL("404.html", dist), "utf8") : await page(path);
    const scripts = [...html.matchAll(/<script\b[^>]*>/g)].map(([tag]) => tag);
    assert.deepEqual(scripts.filter((tag) => !/\ssrc="\/assets\/[^"]+\.js"/.test(tag)), [], `${path} has only external scripts`);
    assert.equal(scripts.length, 1, path);
    assert.doesNotMatch(html, /\sstyle="/, `${path} has no style attributes`);
    assert.doesNotMatch(html, /<style\b/, `${path} has no style elements`);
    assert.doesNotMatch(html, /\s(?:src|href|action)="(?:https?:)?\/\//, `${path} loads nothing from another origin`);
  }
});

test("workspace pages show their heading over a loading state until the session is known", async () => {
  for (const [path, heading] of [["/", "Devices"], ["/users", "Users"], ["/audit", "Audit log"], ["/account", "Your account"]]) {
    const html = await page(path);
    assert.ok(html.includes(`<h1>${heading}</h1>`), path);
    assert.ok(html.includes("Loading…"), path);
    assert.ok(html.includes("Checking session"), path);
    // Nothing that depends on who is signed in.
    assert.doesNotMatch(html, /class="nav-item/, path);
  }
});

test("the sign-in page is a working form before any script runs", async () => {
  const html = await page("/login");
  assert.match(html, /<input id="email" type="email" autoComplete="username"|<input id="email" type="email" autocomplete="username"/);
  assert.match(html, /<input id="password" type="password"/);
  assert.ok(html.includes('href="/reset"'));
});

test("the build carries no hosted-service code and stays small", async () => {
  const assets = await readdir(new URL("assets/", dist));
  const scripts = assets.filter((name) => name.endsWith(".js"));
  // One entry, so every page hydrates without waiting on chunks.
  const html = await page("/");
  const entries = scripts.filter((name) => html.includes(`/assets/${name}`));
  assert.equal(entries.length, 1, "one entry script");
  const bundle = await readFile(new URL(`assets/${entries[0]}`, dist), "utf8");
  for (const name of ["workos", "radix-ui", "cloudflare", "meshrmm.com"]) {
    assert.doesNotMatch(bundle, new RegExp(name, "i"), name);
  }
  assert.ok(bundle.length < 1_300_000, `the bundle is ${bundle.length} bytes`);
});

// xterm.js is loaded only when a terminal opens, the remote tools' panels and
// the server's settings only when their page does, and the browser viewer
// only when it connects.
test("the terminal, the remote tools, the server's settings and the browser viewer are lazy chunks no page loads up front", async () => {
  const assets = await readdir(new URL("assets/", dist));
  const scripts = assets.filter((name) => name.endsWith(".js"));
  const lazy = scripts.filter((name) => !name.startsWith("index-")).sort();
  assert.equal(lazy.length, 4, `only the viewer, the settings, the terminal and the tools are split off: ${lazy}`);
  const [viewer, settings, terminal, tools] = lazy;
  assert.ok(settings.startsWith("server-settings-"), settings);
  assert.ok(viewer.startsWith("remote-view-"), viewer);
  assert.ok(terminal.startsWith("terminal-view-"), terminal);
  assert.ok(tools.startsWith("tools-panels-"), tools);
  const chunk = await readFile(new URL(`assets/${terminal}`, dist), "utf8");
  assert.match(chunk, /xterm/);
  const entry = await readFile(new URL(`assets/${scripts.find((name) => name.startsWith("index-"))}`, dist), "utf8");
  assert.doesNotMatch(entry, /xterm-helper-textarea|WebglAddon/, "xterm stays out of the entry");
  assert.doesNotMatch(entry, /setRemoteDescription|optimizeForLatency/, "the viewer stays out of the entry");
  for (const path of [...PAGES.map((entry) => entry.path), "/404"]) {
    const html = path === "/404" ? await readFile(new URL("404.html", dist), "utf8") : await page(path);
    for (const name of lazy) assert.ok(!html.includes(name), `${path} doesn't load ${name}`);
  }
});
