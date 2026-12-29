// Run with an authenticated Playwright page on the empty Devices page of a
// disposable loopback server. The dashboard, authorization, redemption,
// presence and inventory event stream are real. Only the Agent is simulated.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { request } from "node:https";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

// Presence starts at the server's WebSocket upgrade. Hold the socket open
// just long enough to check what the dashboard receives.
function openAgent(origin, { device_id, agent_token }) {
  return new Promise((resolve, reject) => {
    const socketRequest = request(`${origin}/v1/agents/${device_id}/connect`, {
      agent: false,
      rejectUnauthorized: false, // The throwaway server's self-signed certificate.
      headers: {
        Authorization: `Bearer ${agent_token}`,
        Connection: "Upgrade",
        Upgrade: "websocket",
        "Sec-WebSocket-Version": "13",
        "Sec-WebSocket-Key": randomBytes(16).toString("base64"),
      },
    });
    socketRequest.on("error", reject);
    socketRequest.on("response", (res) => {
      res.resume();
      reject(new Error(`Agent connection failed with HTTP ${res.statusCode}`));
    });
    socketRequest.on("upgrade", (_res, socket) => resolve(socket));
    socketRequest.end();
  });
}

export async function testEnrollment(page) {
  const { origin, hostname, protocol } = new URL(page.url());
  assert.equal(protocol, "https:");
  assert.ok(["localhost", "127.0.0.1", "[::1]"].includes(hostname), "only test on a loopback server");
  const devices = [];
  const sockets = [];
  const dialog = page.getByRole("dialog");
  const platform = dialog.getByLabel("Operating system");
  const create = dialog.getByRole("button", { name: /Create .*command/ });

  async function issue(system) {
    await platform.selectOption(system);
    const answer = page.waitForResponse((response) => response.url() === origin + "/v1/agent-installers");
    await create.click();
    const response = await answer;
    assert.equal(response.status(), 201);
    const { device_id, install_token } = await response.json();
    const command = await dialog.locator("code").innerText();
    const hex = /AUTHORIZATION=([a-f0-9]+)/.exec(command)?.[1];
    assert.ok(hex, "the command supplies the installer bootstrap");
    const bootstrap = JSON.parse(Buffer.from(hex, "hex").toString());
    assert.ok(bootstrap.install_token === install_token, "the command carries the issued authorization");
    assert.deepEqual(Object.keys(bootstrap).sort(), ["expires_at_unix_ms", "install_token", "server"]);
    assert.equal(bootstrap.server, origin);
    assert.match(await dialog.getByRole("timer").innerText(), /^(30:00|29:\d\d)$/);
    return { device_id, token: bootstrap.install_token, system };
  }

  async function redeem({ device_id, token, system }) {
    const response = await page.request.post(origin + "/v1/agent-installers/redeem", {
      // Playwright's request context also carries the test admin's cookie.
      headers: { Authorization: `Bearer ${token}`, Origin: origin, "X-MeshRMM-Request": "1" },
      data: { name: "Enrollment test", redemption_key: randomBytes(32).toString("hex"), platform: system },
    });
    assert.equal(response.status(), 200);
    const config = await response.json();
    assert.equal(config.device_id, device_id);
    devices.push(device_id);
    return config;
  }

  try {
    await page.getByRole("button", { name: "Add your first device" }).click();
    const first = await issue("macos");
    // Clipboard permission can be unavailable even over HTTPS.
    await page.evaluate(() => Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined }));
    await dialog.getByRole("button", { name: "Copy command" }).click();
    await dialog.getByRole("alert").filter({ hasText: "copy it manually" }).waitFor();
    await page.evaluate(() => { delete navigator.clipboard; });
    await dialog.getByText(/Screen & System Audio Recording/).waitFor();
    await platform.selectOption("windows-arm64");
    assert.equal(await dialog.locator("code").count(), 0);
    const second = await issue("linux");
    assert.notEqual(first.device_id, second.device_id);
    await dialog.getByText(/Waiting for the device to enroll/).waitFor();

    // Another computer with the same name comes online first.
    sockets.push(await openAgent(origin, await redeem(first)));
    await page.getByRole("button", { name: "Connection options for Enrollment test" }).first().waitFor();
    await dialog.getByText(/Waiting for the device to enroll/).waitFor();
    const config = await redeem(second);
    await dialog.getByText(/Waiting for the Agent to come online/).waitFor();
    sockets.push(await openAgent(origin, config));
    await dialog.getByRole("heading", { name: "Device connected" }).waitFor();
    assert.equal(await dialog.locator("code").count(), 0);
    const options = dialog.getByRole("button", { name: "Connection options for Enrollment test" });
    await options.click();
    const browser = dialog.getByRole("link", { name: /Console of Enrollment test in a new browser tab/ });
    assert.equal(await browser.getAttribute("href"), "/remote?id=" + second.device_id);
    await options.click();
    await dialog.getByRole("link", { name: "Open device" }).click();
    await page.waitForURL(origin + "/device?id=" + second.device_id);
  } finally {
    for (const socket of sockets) socket.destroy();
    for (const id of devices) {
      const response = await page.request.delete(origin + "/v1/agents/" + id, {
        headers: { Origin: origin, "X-MeshRMM-Request": "1" },
      });
      assert.ok(response.ok(), "remove the temporary device");
    }
    await page.goto(origin);
  }
}

// Standalone run. Choose an unused loopback port and a private directory.
// Ignore inherited MeshRMM configuration so this never uses a real database.
export async function withFreshServer(binary, chromium, run) {
  const listener = createServer();
  listener.listen(0, "127.0.0.1");
  await once(listener, "listening");
  const address = "127.0.0.1:" + listener.address().port;
  const origin = "https://" + address;
  listener.close();
  await once(listener, "close");
  const dir = await mkdtemp(join(tmpdir(), "meshrmm-enrollment-"));
  const config = join(dir, "server.toml");
  let browser;
  let server;
  try {
    await writeFile(config, [
      `public_url = "${origin}"`,
      `http.listen = "${address}"`,
      `data_dir = ${JSON.stringify(join(dir, "data"))}`,
      "turn.enabled = false",
    ].join("\n"), { mode: 0o600 });
    const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith("MESHRMM_")));
    server = spawn(binary, ["--config", config], { env });
    const setup = await new Promise((resolve, reject) => {
      server.on("error", reject);
      server.on("exit", (code) => reject(new Error(`Server exited during startup (${code})`)));
      for (const stream of [server.stderr, server.stdout]) {
        let tail = "";
        stream.on("data", (chunk) => {
          tail = (tail + chunk).slice(-4096);
          const link = tail.match(/\/setup#token=[a-f0-9]{64}/);
          if (link) resolve(origin + link[0]);
        });
      }
    });
    browser = await chromium.launch({ executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH });
    const page = await browser.newPage({ ignoreHTTPSErrors: true });
    const errors = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.goto(setup);
    await page.locator("#instance-name").fill("MeshRMM test server");
    await page.locator("#display-name").fill("Test admin");
    await page.locator("#email").fill("admin@example.com");
    const password = randomBytes(24).toString("hex");
    await page.getByLabel("Password", { exact: true }).fill(password);
    await page.getByLabel("Confirm password").fill(password);
    await page.getByRole("button", { name: "Create administrator" }).click();
    await page.waitForURL(origin + "/");
    await run(page);
    assert.deepEqual(errors, []);
  } finally {
    await browser?.close();
    if (server?.pid && server.exitCode === null && server.signalCode === null) {
      server.kill("SIGTERM");
      await once(server, "exit");
    }
    await rm(dir, { recursive: true, force: true });
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  assert.ok(process.argv[2], "usage: node scripts/test-enrollment.mjs /path/to/meshrmm-server");
  const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");
  await withFreshServer(process.argv[2], chromium, testEnrollment);
  console.log("First admin, installer commands, enrollment, presence and device navigation passed.");
}
