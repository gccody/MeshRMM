import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import {
  WINDOWS_VIEWER,
  detectViewerPlatform,
  viewerDownloadProblem,
  viewerInstallCommand,
  viewerSystem,
} from "../features/session/viewer-downloads.ts";
import {
  LAUNCH_DETECT_MS,
  LAUNCH_WATCH_MS,
  isOpeningExternalLink,
  openExternalLink,
  watchViewerLaunch,
} from "../features/session/viewer-launch.ts";

const WINDOWS_CHROME = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const MAC_SAFARI = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const LINUX_FIREFOX = "Mozilla/5.0 (X11; Linux x86_64; rv:142.0) Gecko/20100101 Firefox/142.0";
const LINUX_ARM_FIREFOX = "Mozilla/5.0 (X11; Linux aarch64; rv:142.0) Gecko/20100101 Firefox/142.0";
const CHROMEOS_CHROME = "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const ANDROID_CHROME = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Mobile Safari/537.36";

test("the viewer build follows the browser's platform", () => {
  const cases = [
    ["Windows Chrome", { userAgent: WINDOWS_CHROME, maxTouchPoints: 0 }, "windows-x64"],
    ["UA-CH Windows with a reduced user agent", { userAgent: "Mozilla/5.0", userAgentData: { platform: "Windows" } }, "windows-x64"],
    ["Windows touch laptop", { userAgent: WINDOWS_CHROME, maxTouchPoints: 10 }, "windows-x64"],
    ["macOS Safari", { userAgent: MAC_SAFARI, maxTouchPoints: 0 }, "macos-arm64"],
    ["macOS with a touch-emulating extension", { userAgent: MAC_SAFARI, maxTouchPoints: 1 }, "macos-arm64"],
    ["iPad asking for the desktop site", { userAgent: MAC_SAFARI, maxTouchPoints: 5 }, null],
    ["Linux", { userAgent: LINUX_FIREFOX, maxTouchPoints: 0 }, "linux-x64"],
    ["Linux on ARM", { userAgent: LINUX_ARM_FIREFOX, maxTouchPoints: 0 }, "linux-arm64"],
    ["UA-CH Linux with a reduced user agent", { userAgent: "Mozilla/5.0", userAgentData: { platform: "Linux" } }, "linux-x64"],
    ["ChromeOS", { userAgent: CHROMEOS_CHROME, maxTouchPoints: 0, userAgentData: { platform: "Chrome OS" } }, null],
    ["Android", { userAgent: ANDROID_CHROME, maxTouchPoints: 5, userAgentData: { platform: "Android" } }, null],
    ["no navigator (server render)", null, null],
  ];
  for (const [name, nav, expected] of cases) {
    assert.equal(detectViewerPlatform(nav), expected, name);
  }
});

test("the website installs the builds the release publishes", async () => {
  const releaseAssets = await readFile(new URL("../../scripts/release-artifacts.mjs", import.meta.url), "utf8");
  const script = await readFile(new URL("../public/install-viewer.sh", import.meta.url), "utf8");
  assert.ok(releaseAssets.includes(`"client-windows-x64": "${WINDOWS_VIEWER.slice("/downloads/".length)}"`));
  assert.ok(releaseAssets.includes('"client-macos-arm64": "meshrmm-remote-macos-arm64.zip"'));
  assert.ok(script.includes("download meshrmm-remote-macos-arm64.zip "));
  assert.ok(script.includes('download "meshrmm-remote-linux-$ARCH" '));
  for (const arch of ["x64", "arm64"]) {
    assert.ok(releaseAssets.includes(`"client-linux-${arch}": "meshrmm-remote-linux-${arch}"`));
    assert.ok(script.includes(`ARCH=${arch} ;;`));
    assert.equal(viewerSystem(`linux-${arch}`), "linux");
  }
});

test("one command installs the viewer on a Mac or a Linux computer", () => {
  const origin = "https://rmm.example.com";
  assert.equal(viewerInstallCommand("macos", origin), `curl -fsSL ${origin}/install-viewer.sh | sh -s -- ${origin}`);
  assert.equal(
    viewerInstallCommand("linux", origin),
    `(curl -fsSL ${origin}/install-viewer.sh 2>/dev/null || wget -nv -O- ${origin}/install-viewer.sh) | sh -s -- ${origin}`,
  );
});

function fakeEnv({ visibilityState = "visible", focused = true } = {}) {
  const document = Object.assign(new EventTarget(), {
    visibilityState,
    hasFocus: () => focused,
  });
  return {
    window: new EventTarget(),
    document,
    setTimeout: (callback, delayMs) => setTimeout(callback, delayMs),
    clearTimeout: (handle) => clearTimeout(handle),
  };
}

function watch(env) {
  const outcomes = [];
  const cancel = watchViewerLaunch(env, (outcome) => outcomes.push(outcome));
  return { outcomes, cancel };
}

test("losing focus soon after the link opens is a handoff", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const env = fakeEnv();
  const { outcomes } = watch(env);
  t.mock.timers.tick(1_000);
  env.window.dispatchEvent(new Event("blur"));
  assert.deepEqual(outcomes, ["handed-off"]);
  // Later signals and timers report nothing more.
  env.window.dispatchEvent(new Event("blur"));
  t.mock.timers.tick(LAUNCH_WATCH_MS);
  assert.deepEqual(outcomes, ["handed-off"]);
});

test("pagehide and a hidden page also count as a handoff", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const hidden = fakeEnv();
  const first = watch(hidden);
  hidden.document.visibilityState = "hidden";
  hidden.document.dispatchEvent(new Event("visibilitychange"));
  assert.deepEqual(first.outcomes, ["handed-off"]);

  const unloaded = fakeEnv();
  const second = watch(unloaded);
  unloaded.window.dispatchEvent(new Event("pagehide"));
  assert.deepEqual(second.outcomes, ["handed-off"]);

  // Becoming visible is not a signal.
  const shown = fakeEnv();
  const third = watch(shown);
  shown.document.dispatchEvent(new Event("visibilitychange"));
  assert.deepEqual(third.outcomes, []);
});

test("no signal is reported as not detected, and a later one upgrades it", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const env = fakeEnv();
  const { outcomes } = watch(env);
  t.mock.timers.tick(LAUNCH_DETECT_MS - 1);
  assert.deepEqual(outcomes, []);
  t.mock.timers.tick(1);
  assert.deepEqual(outcomes, ["not-detected"]);
  t.mock.timers.tick(30_000 - LAUNCH_DETECT_MS);
  env.window.dispatchEvent(new Event("blur"));
  assert.deepEqual(outcomes, ["not-detected", "handed-off"]);
});

test("signals after the handoff token expires are ignored", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const env = fakeEnv();
  const { outcomes } = watch(env);
  t.mock.timers.tick(61_000);
  env.window.dispatchEvent(new Event("blur"));
  env.window.dispatchEvent(new Event("pagehide"));
  assert.deepEqual(outcomes, ["not-detected"]);
});

test("a cancelled watch reports nothing", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const env = fakeEnv();
  const { outcomes, cancel } = watch(env);
  t.mock.timers.tick(500);
  cancel();
  env.window.dispatchEvent(new Event("blur"));
  t.mock.timers.tick(LAUNCH_WATCH_MS);
  assert.deepEqual(outcomes, []);
  cancel();
});

test("a page that is already hidden or unfocused cannot tell", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  for (const state of [{ visibilityState: "hidden" }, { focused: false }]) {
    const env = fakeEnv(state);
    const { outcomes } = watch(env);
    env.window.dispatchEvent(new Event("blur"));
    t.mock.timers.tick(LAUNCH_WATCH_MS);
    assert.deepEqual(outcomes, ["unknown"]);
  }
});

test("leave-page guards can tell an external link from leaving", () => {
  const seen = [];
  openExternalLink("meshrmm://connect?handoff=x", { assign: (url) => seen.push([url, isOpeningExternalLink()]) });
  assert.deepEqual(seen, [["meshrmm://connect?handoff=x", true]]);
  assert.equal(isOpeningExternalLink(), false);
  assert.throws(() => openExternalLink("meshrmm://x", { assign: () => { throw new Error("blocked"); } }), /blocked/);
  assert.equal(isOpeningExternalLink(), false);
});

test("a viewer download the server can't serve yet shows the server's reason", async () => {
  const href = WINDOWS_VIEWER;
  const signing = "The server is still signing the Windows builds with your code signing certificate. Try again in a few minutes.";
  // The server's answers, in turn, and the requests it got.
  const server = (...answers) => {
    const requests = [];
    const fetcher = async (url, init) => {
      requests.push([url, init?.method ?? "GET"]);
      return answers.shift()();
    };
    return { requests, fetcher };
  };
  const unavailable = () => Response.json({ error: signing }, { status: 503 });
  const build = () => new Response("MZ viewer");

  let { requests, fetcher } = server(unavailable, unavailable);
  assert.equal(await viewerDownloadProblem(href, fetcher), signing);
  assert.deepEqual(requests, [[href, "HEAD"], [href, "GET"]]);

  // Ready: only the HEAD request, and the browser downloads it.
  ({ requests, fetcher } = server(build));
  assert.equal(await viewerDownloadProblem(href, fetcher), null);
  assert.deepEqual(requests, [[href, "HEAD"]]);

  // Ready by the time it asked why not.
  ({ fetcher } = server(unavailable, build));
  assert.equal(await viewerDownloadProblem(href, fetcher), null);

  // A 503 without the server's message.
  ({ fetcher } = server(unavailable, () => new Response("busy", { status: 503 })));
  assert.match(await viewerDownloadProblem(href, fetcher), /isn't available yet/);

  // Any other answer that isn't the build: the server's message, or its status.
  const missing = () => Response.json({ error: "no such download" }, { status: 404 });
  ({ requests, fetcher } = server(missing, missing));
  assert.equal(await viewerDownloadProblem(href, fetcher), "no such download");
  assert.deepEqual(requests, [[href, "HEAD"], [href, "GET"]]);
  ({ fetcher } = server(missing, () => new Response("<html>Bad gateway</html>", { status: 502 })));
  assert.equal(await viewerDownloadProblem(href, fetcher), "This download isn't available: the server answered 502.");
  ({ fetcher } = server(missing, build));
  assert.equal(await viewerDownloadProblem(href, fetcher), null);
});
