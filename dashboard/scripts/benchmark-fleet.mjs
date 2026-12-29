// node --experimental-strip-types scripts/benchmark-fleet.mjs
// Local CPU time in ms for the store and the Devices page's filters. Excludes
// network, JSON decoding, React and layout. Run twice on the same machine
// when comparing changes. No server, Agent or browser is needed.
import assert from "node:assert/strict";
import { DeviceStore } from "../features/agents/device-store.ts";
import { DEFAULT_DEVICE_FILTERS, filterAgents } from "../features/agents/device-filters.ts";
import { compareAgents } from "../features/agents/model.ts";

function inventory(size) {
  const companies = Array.from({ length: 20 }, (_, i) => ({ id: `c${i}`, name: `Company ${i}` }));
  const tags = Array.from({ length: 32 }, (_, i) => ({ id: `t${i}`, name: `Region ${i}`, color: "blue" }));
  const agents = Array.from({ length: size }, (_, i) => ({
    id: `device-${i}`, name: `Office-${String(i).padStart(5, "0")}`, platform: "windows",
    company_id: companies[i % companies.length].id, tag_ids: [tags[i % tags.length].id],
    connected: i % 4 !== 0, agent_version: "1.0.0", notes_revision: 0, created_at: i,
    system: {
      os: "Windows 11", manufacturer: "Example", model: "Workstation",
      serial_number: `SN-${i}`, ip_addresses: [`10.0.${i >> 8}.${i % 256}`],
      public_ip: null, received_at: i,
    },
  }));
  return { agents: agents.sort(compareAgents), companies, tags };
}

function run(size) {
  const wire = JSON.stringify(inventory(size));
  const store = new DeviceStore({ schedule: (flush) => flush() });
  store.replace(JSON.parse(wire));
  const search = (query) => filterAgents(store.agents(), { ...DEFAULT_DEVICE_FILTERS, query }, store.tags());
  // Like the memoized list on Devices, refresh its current search when a
  // new snapshot changes any of the inputs.
  let lists = 0;
  const refresh = [];
  const typing = [];
  for (let i = -4; i < 20; i++) {
    const snapshot = JSON.parse(wire);
    const current = store.agents();
    const tags = store.tags();
    const start = performance.now();
    store.replace(snapshot);
    if (store.agents() !== current || store.tags() !== tags) {
      if (i >= 0) lists++;
      assert.equal(search("Windows").length, size);
    }
    const updated = performance.now();
    for (const query of ["s", "sn", "sn-", "sn-1", "sn-10"]) assert.ok(search(query).length);
    if (i >= 0) {
      refresh.push(updated - start);
      typing.push(performance.now() - updated);
    }
  }
  function median(samples) {
    samples.sort((a, b) => a - b);
    return ((samples[9] + samples[10]) / 2).toFixed(3);
  }
  return { devices: size, refresh_ms: median(refresh), five_queries_ms: median(typing), list_rebuilds: lists, refreshes: refresh.length };
}

console.table([100, 1_000, 10_000].map(run));
