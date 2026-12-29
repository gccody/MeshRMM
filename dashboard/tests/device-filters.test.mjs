import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_DEVICE_FILTERS,
  DEFAULT_DEVICE_SORT,
  NO_COMPANY,
  MAX_DEVICE_QUERY_LENGTH,
  MAX_FILTER_TAGS,
  filterAgents,
  parseDeviceFilters,
  parseDeviceSort,
  serializeDeviceFilters,
} from "../features/agents/device-filters.ts";

test("parses the defaults from an empty or missing search", () => {
  assert.deepEqual(parseDeviceFilters(new URLSearchParams()), DEFAULT_DEVICE_FILTERS);
  assert.deepEqual(parseDeviceFilters(null), { query: "", status: "all", company: "", tags: [], tagMatch: "any" });
});

test("reads the query and status, falling back to all for an unknown status", () => {
  assert.deepEqual(parseDeviceFilters(new URLSearchParams("q=alpha&status=offline")), { query: "alpha", status: "offline", company: "", tags: [], tagMatch: "any" });
  assert.deepEqual(parseDeviceFilters(new URLSearchParams("status=online")), { query: "", status: "online", company: "", tags: [], tagMatch: "any" });
  for (const status of ["ONLINE", "idle", "", "all"]) {
    assert.equal(parseDeviceFilters(new URLSearchParams({ status })).status, "all", status);
  }
});

test("caps a long query", () => {
  const query = "x".repeat(MAX_DEVICE_QUERY_LENGTH + 50);
  assert.equal(parseDeviceFilters(new URLSearchParams({ q: query })).query.length, MAX_DEVICE_QUERY_LENGTH);
  assert.equal(serializeDeviceFilters({ query, status: "all", company: "", tags: [], tagMatch: "any" }), `?q=${"x".repeat(MAX_DEVICE_QUERY_LENGTH)}`);
});

test("serialization omits defaults and encodes reserved characters", () => {
  assert.equal(serializeDeviceFilters(DEFAULT_DEVICE_FILTERS), "");
  assert.equal(serializeDeviceFilters({ query: "", status: "online", company: "", tags: [], tagMatch: "any" }), "?status=online");
  assert.equal(serializeDeviceFilters({ query: "alpha", status: "all", company: "", tags: [], tagMatch: "any" }), "?q=alpha");
  const search = serializeDeviceFilters({ query: "a&b=c #?/+%", status: "offline", company: "", tags: [], tagMatch: "any" });
  assert.equal(search, "?q=a%26b%3Dc+%23%3F%2F%2B%25&status=offline");
  assert.deepEqual(parseDeviceFilters(new URLSearchParams(search)), { query: "a&b=c #?/+%", status: "offline", company: "", tags: [], tagMatch: "any" });
});

test("filters by case-insensitive name or ID and by connection status", () => {
  const agents = [
    { id: "dev-001", name: "Front Desk", platform: "windows", connected: true },
    { id: "dev-002", name: "Warehouse PC", platform: "windows", connected: false },
    { id: "LAB-9", name: "Lab", platform: "windows", connected: true },
  ];
  const ids = (filters) => filterAgents(agents, filters).map((agent) => agent.id);
  assert.deepEqual(ids(DEFAULT_DEVICE_FILTERS), ["dev-001", "dev-002", "LAB-9"]);
  assert.deepEqual(ids({ query: "front DESK", status: "all", company: "", tags: [], tagMatch: "any" }), ["dev-001"]);
  assert.deepEqual(ids({ query: "lab-9", status: "all", company: "", tags: [], tagMatch: "any" }), ["LAB-9"]);
  assert.deepEqual(ids({ query: "  DEV-00 ", status: "all", company: "", tags: [], tagMatch: "any" }), ["dev-001", "dev-002"]);
  assert.deepEqual(ids({ query: "", status: "online", company: "", tags: [], tagMatch: "any" }), ["dev-001", "LAB-9"]);
  assert.deepEqual(ids({ query: "dev", status: "offline", company: "", tags: [], tagMatch: "any" }), ["dev-002"]);
  assert.deepEqual(ids({ query: "nothing", status: "all", company: "", tags: [], tagMatch: "any" }), []);
});

test("searches the operating system, model, serial number and addresses too", () => {
  const system = (os, model, serial_number, ip_addresses, public_ip = null) => ({ os, manufacturer: "Dell Inc.", model, serial_number, ip_addresses, public_ip, received_at: 1 });
  const agents = [
    { id: "w", name: "Desk", platform: "windows", connected: true, system: system("Windows 11 Pro 24H2", "OptiPlex 7090", "ABC123", ["10.1.2.3"], "203.0.113.9") },
    { id: "l", name: "Server", platform: "linux", connected: true, system: system("Ubuntu 24.04.3 LTS", "Virtual Machine", null, ["192.168.7.20", "2001:db8::20"]) },
    { id: "n", name: "New", platform: "macos", connected: false, system: null },
  ];
  const ids = (query) => filterAgents(agents, { ...DEFAULT_DEVICE_FILTERS, query }).map((agent) => agent.id);
  assert.deepEqual(ids("windows 11"), ["w"]);
  assert.deepEqual(ids("ubuntu"), ["l"]);
  assert.deepEqual(ids("optiplex"), ["w"]);
  assert.deepEqual(ids("dell"), ["w", "l"]);
  assert.deepEqual(ids("abc1"), ["w"]);
  assert.deepEqual(ids("192.168.7"), ["l"]);
  assert.deepEqual(ids("2001:DB8"), ["l"]);
  assert.deepEqual(ids("203.0.113"), ["w"]);
  assert.deepEqual(ids("new"), ["n"]);
});

test("filters by company, or by having none", () => {
  const agents = [
    { id: "a", name: "A", platform: "windows", connected: true, company_id: "acme" },
    { id: "b", name: "B", platform: "windows", connected: false, company_id: null },
    { id: "c", name: "C", platform: "windows", connected: true },
  ];
  const ids = (company) => filterAgents(agents, { ...DEFAULT_DEVICE_FILTERS, company }).map((agent) => agent.id);
  assert.deepEqual(ids(""), ["a", "b", "c"]);
  assert.deepEqual(ids("acme"), ["a"]);
  assert.deepEqual(ids(NO_COMPANY), ["b", "c"]);
  assert.deepEqual(ids("other"), []);
  const search = serializeDeviceFilters({ query: "", status: "online", company: "acme", tags: [], tagMatch: "any" });
  assert.equal(search, "?status=online&company=acme");
  assert.deepEqual(parseDeviceFilters(new URLSearchParams(search)), { query: "", status: "online", company: "acme", tags: [], tagMatch: "any" });
  assert.equal(parseDeviceFilters(new URLSearchParams({ company: "x".repeat(65) })).company, "");
});

test("filters by tags, any or all, and keeps them in the URL", () => {
  const agents = [
    { id: "a", name: "A", platform: "linux", connected: true, tag_ids: ["web", "london"] },
    { id: "b", name: "B", platform: "linux", connected: true, tag_ids: ["web"] },
    { id: "c", name: "C", platform: "linux", connected: true },
  ];
  const ids = (tags, tagMatch) => filterAgents(agents, { ...DEFAULT_DEVICE_FILTERS, tags, tagMatch }).map((agent) => agent.id);
  assert.deepEqual(ids([], "any"), ["a", "b", "c"]);
  assert.deepEqual(ids(["web", "london"], "any"), ["a", "b"]);
  assert.deepEqual(ids(["web", "london"], "all"), ["a"]);
  assert.deepEqual(ids(["gone"], "any"), []);
  const search = serializeDeviceFilters({ ...DEFAULT_DEVICE_FILTERS, tags: ["web", "london"], tagMatch: "all" });
  assert.equal(search, "?tags=web%2Clondon&tag_match=all");
  assert.deepEqual(parseDeviceFilters(new URLSearchParams(search)), { ...DEFAULT_DEVICE_FILTERS, tags: ["web", "london"], tagMatch: "all" });
  assert.equal(serializeDeviceFilters({ ...DEFAULT_DEVICE_FILTERS, tags: [], tagMatch: "all" }), "");
  const parsed = parseDeviceFilters(new URLSearchParams({ tags: `a,,a,${"x".repeat(65)},${Array.from({ length: 30 }, (_, index) => `t${index}`).join(",")}`, tag_match: "most" }));
  assert.equal(parsed.tags.length, MAX_FILTER_TAGS);
  assert.equal(parsed.tags[0], "a");
  assert.equal(parsed.tagMatch, "any");
});

test("search matches tag names", () => {
  const tags = [{ id: "web", name: "Web servers", color: "blue" }];
  const agents = [
    { id: "a", name: "A", platform: "linux", connected: true, tag_ids: ["web"] },
    { id: "b", name: "B", platform: "linux", connected: true },
  ];
  const found = filterAgents(agents, { ...DEFAULT_DEVICE_FILTERS, query: "SERVERS" }, tags).map((agent) => agent.id);
  assert.deepEqual(found, ["a"]);
});

test("search text follows changed devices and renamed or removed tags", () => {
  const tags = [{ id: "t", name: "Lab", color: "green" }];
  const original = { id: "a", name: "Desk", connected: true, tag_ids: ["t"] };
  const matches = (agent, tags, query) => filterAgents([agent], { ...DEFAULT_DEVICE_FILTERS, query }, tags).length;
  assert.equal(matches(original, tags, "Lab"), 1);
  const renamed = [{ ...tags[0], name: "Office" }];
  assert.equal(matches(original, renamed, "Lab"), 0);
  assert.equal(matches(original, renamed, "Office"), 1);
  assert.equal(matches(original, [], "Office"), 0);
  assert.equal(matches({ ...original, name: "Server" }, tags, "Desk"), 0);
  assert.equal(matches({ ...original, tag_ids: [] }, tags, "Lab"), 0);
});

test("keeps a column sort in the URL, either way, and leaves the default out", () => {
  assert.deepEqual(parseDeviceSort("name"), { key: "name", descending: false });
  assert.deepEqual(parseDeviceSort("-enrolled"), { key: "enrolled", descending: true });
  for (const value of [null, undefined, "", "-", "colour", "--name", "Name"]) {
    assert.deepEqual(parseDeviceSort(value), DEFAULT_DEVICE_SORT, String(value));
  }
  const sorted = { ...DEFAULT_DEVICE_FILTERS, status: "online", sort: { key: "ip", descending: true } };
  const search = serializeDeviceFilters(sorted);
  assert.equal(search, "?status=online&sort=-ip");
  assert.deepEqual(parseDeviceFilters(new URLSearchParams(search)), sorted);
  // The list's own order isn't written, and reads back as no sort at all.
  assert.equal(serializeDeviceFilters({ ...DEFAULT_DEVICE_FILTERS, sort: DEFAULT_DEVICE_SORT }), "");
  assert.equal(parseDeviceFilters(new URLSearchParams("sort=status")).sort, undefined);
  assert.deepEqual(parseDeviceFilters(new URLSearchParams("sort=-status")).sort, { key: "status", descending: true });
});

test("the search matches a device's Agent version", () => {
  const agents = [
    { id: "a", name: "Desk", connected: true, agent_version: "0.6.1" },
    { id: "b", name: "Laptop", connected: true, agent_version: "0.5.0" },
    { id: "c", name: "Server", connected: false },
  ];
  assert.deepEqual(filterAgents(agents, { ...DEFAULT_DEVICE_FILTERS, query: "0.6" }).map((agent) => agent.id), ["a"]);
});
