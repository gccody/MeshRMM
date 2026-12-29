// Exercise the built dashboard and a disposable, authenticated server.
import assert from "node:assert/strict";
import { PAGES } from "../src/pages.ts";
import { withFreshServer } from "./test-enrollment.mjs";

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");
assert.ok(process.argv[2], "usage: node scripts/test-workspace.mjs /path/to/meshrmm-server");
await withFreshServer(process.argv[2], chromium, async (page) => {
  const origin = new URL(page.url()).origin;
  const button = (name) => page.getByRole("button", { name, exact: true });

  // A stale tab after a deployment should allow explicit recovery.
  await page.route("**/assets/audit-panel-*.js", (route) => route.abort(), { times: 1 });
  await page.goto(origin + "/audit");
  await button("Reload page").click();
  await page.waitForLoadState("networkidle");
  assert.equal(await button("Reload page").count(), 0);
  assert.match(await page.locator("body").innerText(), /Audit/);

  await page.goto(origin + "/tags");
  await button("New tag").click();
  await page.getByLabel("Name", { exact: true }).fill("Keyboard test");
  await button("Create tag").click();
  const remove = button("Delete Keyboard test");
  const question = page.getByRole("dialog", { name: "Delete tag" });
  for (const key of ["Escape", "Enter"]) {
    await remove.click();
    await question.waitFor();
    assert.equal(await button("Cancel").evaluate((node) => node === document.activeElement), true);
    await page.keyboard.press(key);
    await question.waitFor({ state: "detached" });
    assert.equal(await remove.evaluate((node) => node === document.activeElement), true);
  }
  await remove.click();
  await question.getByRole("button", { name: "Delete tag" }).click();
  await remove.waitFor({ state: "detached" });
  console.log("Asset recovery, keyboard cancellation, focus return and confirmed deletion passed.");

  const issues = [];
  await Promise.all(["light", "dark"].flatMap((colorScheme) => [375, 1440].map(async (width) => {
    const tab = await page.context().browser().newPage({ ignoreHTTPSErrors: true, storageState: await page.context().storageState() });
    await tab.emulateMedia({ colorScheme });
    await tab.setViewportSize({ width, height: 850 });
    tab.on("pageerror", (error) => issues.push([tab.url(), error.message]));
    for (const { path } of PAGES) {
      const response = await tab.goto(origin + path, { waitUntil: "networkidle" });
      const result = await tab.evaluate(() => ({
        overflow: document.documentElement.scrollWidth - innerWidth,
        failed: !document.body.innerText.trim() || document.body.innerText.includes("This page couldn’t load."),
      }));
      if (!response.ok() || result.overflow > 1 || result.failed) issues.push([path, width, colorScheme, result]);
    }
    await tab.close();
  })));
  assert.deepEqual(issues, []);
  console.log(PAGES.length, "routes passed at both widths in both themes.");

  // Replace only the inventory stream. Exercise the actual page, including
  // rendering and scrolling, independently of the store microbenchmark.
  const connected = Promise.withResolvers();
  await page.routeWebSocket("**/v1/events", (socket) => connected.resolve(socket));
  await page.goto(origin);
  const socket = await connected.promise;
  const search = page.getByRole("searchbox", { name: "Search devices" });
  const rows = (count) => page.locator(`.device-table[aria-rowcount="${count + 1}"]`).waitFor();
  const visibleRows = page.locator(".device-table-body .device-row");
  let revision = 0;
  for (const count of [100, 1_000, 10_000]) {
    const agents = Array.from({ length: count }, (_, index) => {
      const serial = String(index).padStart(5, "0");
      return {
        id: "d" + index, name: "Desk-" + serial, connected: true, platform: "linux", tag_ids: ["tag-a"],
        system: { os: "Linux", manufacturer: "QA", model: "VM", serial_number: "Serial-" + serial, ip_addresses: [], received_at: 7 },
      };
    });
    const tags = [{ id: "tag-a", name: "Inside", color: "blue" }];
    const refresh = () => socket.send(JSON.stringify({
      type: "snapshot", revision: ++revision, generated_at_unix_ms: Date.now(), agents, tags, companies: [],
    }));
    refresh();
    await rows(count);
    assert.ok(await visibleRows.count() < 50);
    const last = agents.at(-1);
    await search.fill(last.system.serial_number);
    await rows(1);
    await page.getByText(last.name, { exact: true }).first().waitFor();
    await search.fill("Inside");
    await rows(count);
    tags[0].name = "Outside";
    refresh();
    await page.getByText("No matching devices").waitFor();
    await search.fill("Outside");
    await rows(count);
    await search.fill("");
    await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
    await page.locator(`.device-row[aria-rowindex="${count + 1}"]`).waitFor();
    assert.ok(await visibleRows.count() < 50);
    const position = await page.evaluate(() => window.scrollY);
    assert.ok(position > 0);
    refresh();
    last.name = "ZZZ renamed";
    refresh();
    await page.getByText(last.name, { exact: true }).first().waitFor();
    assert.equal(await page.evaluate(() => window.scrollY), position);
    await page.evaluate(() => window.scrollTo(0, 0));
    console.log(count, "simulated devices passed search, live refresh and scrolling.");
  }
});
