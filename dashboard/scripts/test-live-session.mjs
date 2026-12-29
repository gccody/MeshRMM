// Use a disposable server, a test account and a desktop showing motion.
// The account must be allowed to start a session and to see a busy device.
// Do not pass a password or a session token on the command line.
import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";

const [, , address, device, storageState, seconds = "60"] = process.argv;
assert.ok(storageState, "usage: node scripts/test-live-session.mjs https://localhost:PORT DEVICE_ID STORAGE_STATE [SECONDS]");
const url = new URL("/remote", address);
assert.ok(url.protocol === "https:" && ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname));
assert.ok(Number.isSafeInteger(Number(seconds)) && Number(seconds) > 0);
url.searchParams.set("id", device);

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");
const browser = await chromium.launch({ executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH });
try {
  const context = await browser.newContext({ storageState, ignoreHTTPSErrors: true });
  const errors = [];
  context.on("page", (tab) => tab.on("pageerror", (error) => errors.push(error.message)));
  const page = await context.newPage();
  await page.addInitScript(() => {
    window.pictures = 0;
    const draw = CanvasRenderingContext2D.prototype.drawImage;
    CanvasRenderingContext2D.prototype.drawImage = function (image, ...args) {
      const result = draw.call(this, image, ...args);
      if (image instanceof VideoFrame) {
        window.pictures++;
        window.firstDraw ??= performance.now();
        window.lastDraw = performance.now();
      }
      return result;
    };
    const Peer = window.RTCPeerConnection;
    window.RTCPeerConnection = class extends Peer {
      constructor(...args) {
        super(...args);
        window.peer = this;
      }
    };
  });
  await page.goto(url.href);
  await page.waitForFunction(() => window.pictures > 0);
  console.log("First picture in ms", await page.evaluate(() => window.firstDraw));

  const other = await context.newPage();
  await other.goto(url.href);
  await other.getByRole("button", { name: "Close that session and connect" }).waitFor();
  await other.close();
  assert.equal(await page.evaluate(() => window.peer.connectionState), "connected");
  console.log("Busy response left the first viewer connected.");

  // close() does not dispatch connectionstatechange for the local peer.
  // Deliver that signal explicitly, then require video over a new peer.
  await page.evaluate(() => {
    window.startRecovery = performance.now();
    window.lost = window.peer;
    window.lost.close();
    window.lost.dispatchEvent(new Event("connectionstatechange"));
    window.firstDraw = null;
  });
  await page.waitForFunction(() => window.peer !== window.lost && window.peer.connectionState === "connected" && window.firstDraw);
  console.log("Recovery in ms", await page.evaluate(() => window.firstDraw - window.startRecovery));
  const started = Date.now();
  const end = started + 1000 * Number(seconds);
  while (Date.now() < end) {
    await delay(Math.min(10_000, end - Date.now()));
    const sample = await page.evaluate(() => ({
      frames: window.pictures,
      lastFrameAgeMs: Math.round(performance.now() - window.lastDraw),
      state: window.peer.connectionState,
    }));
    console.log(Math.round((Date.now() - started) / 1000), sample);
    assert.ok(sample.lastFrameAgeMs < 15_000, "No fresh picture for 15 seconds on the moving desktop");
    assert.deepEqual(errors, []);
  }
  await page.getByRole("button", { name: "Disconnect", exact: true }).click();
  const confirm = page.getByRole("dialog").getByRole("button", { name: "Disconnect", exact: true });
  if (await confirm.isVisible()) await confirm.click();
  await page.getByText("Session ended", { exact: true }).waitFor();
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
