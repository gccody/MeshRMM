import { type FieldFilter, parseFieldFilter, writeFieldFilter } from "../custom-fields/model.ts";
import { type TagMatch, hasTags, tagLookup } from "../tags/model.ts";
import type { Agent, Tag } from "./types.ts";

// The Devices filters live in the URL (?q=…&status=…&company=…&tags=…) so a
// reload, a shared link, or the Devices navigation entry restores them.
// "maintenance" is the devices in maintenance now, online or not.
export type AgentStatusFilter = "all" | "online" | "offline" | "maintenance";

// A company's ID, NO_COMPANY for devices in none, or "" for every device.
export type CompanyFilter = string;
export const NO_COMPANY = "none";

// What the list is ordered by. "status" is online devices first, then by
// name, as the list starts.
export type DeviceSortKey = "status" | "name" | "company" | "os" | "ip" | "model" | "serial" | "agent_version" | "enrolled";
export type DeviceSort = { key: DeviceSortKey; descending: boolean };
export const DEFAULT_DEVICE_SORT: DeviceSort = { key: "status", descending: false };
const SORT_KEYS: readonly DeviceSortKey[] = ["status", "name", "company", "os", "ip", "model", "serial", "agent_version", "enrolled"];

// Tags' IDs (devices with any, or all, of them), or none for every device.
// `field` keeps the devices whose custom field matches, which the server
// finds (see filterAgents). `sort` is there only when it isn't the default.
export type DeviceFilters = { query: string; status: AgentStatusFilter; company: CompanyFilter; tags: string[]; tagMatch: TagMatch; field?: FieldFilter | null; sort?: DeviceSort };

export const DEFAULT_DEVICE_FILTERS: DeviceFilters = { query: "", status: "all", company: "", tags: [], tagMatch: "any" };
export const MAX_DEVICE_QUERY_LENGTH = 200;
const MAX_COMPANY_LENGTH = 64;
const MAX_TAG_ID_LENGTH = 64;
export const MAX_FILTER_TAGS = 20;

const STATUSES: readonly AgentStatusFilter[] = ["all", "online", "offline", "maintenance"];

export function isAgentStatusFilter(value: unknown): value is AgentStatusFilter {
  return STATUSES.includes(value as AgentStatusFilter);
}

export function clampDeviceQuery(query: string) {
  return query.slice(0, MAX_DEVICE_QUERY_LENGTH);
}

// "name" sorts by name, "-name" the other way.
export function parseDeviceSort(value: string | null | undefined): DeviceSort {
  const descending = Boolean(value?.startsWith("-"));
  const key = descending ? value?.slice(1) : value;
  return SORT_KEYS.includes(key as DeviceSortKey) ? { key: key as DeviceSortKey, descending } : DEFAULT_DEVICE_SORT;
}

export const isDefaultSort = (sort: DeviceSort | undefined) => !sort || (sort.key === DEFAULT_DEVICE_SORT.key && sort.descending === DEFAULT_DEVICE_SORT.descending);

export function parseDeviceFilters(params: { get(name: string): string | null } | null | undefined): DeviceFilters {
  const status = params?.get("status");
  const company = params?.get("company") ?? "";
  const tags = (params?.get("tags") ?? "").split(",").filter((id) => id && id.length <= MAX_TAG_ID_LENGTH);
  const field = parseFieldFilter(params);
  const sort = parseDeviceSort(params?.get("sort"));
  return {
    ...(field ? { field } : {}),
    ...(isDefaultSort(sort) ? {} : { sort }),
    query: clampDeviceQuery(params?.get("q") ?? ""),
    status: isAgentStatusFilter(status) ? status : "all",
    company: company.length <= MAX_COMPANY_LENGTH ? company : "",
    tags: [...new Set(tags)].slice(0, MAX_FILTER_TAGS),
    tagMatch: params?.get("tag_match") === "all" ? "all" : "any",
  };
}

// Returns "" for the defaults, otherwise a "?…" search string.
export function serializeDeviceFilters({ query, status, company, tags, tagMatch, field, sort }: DeviceFilters) {
  const params = new URLSearchParams();
  if (query) params.set("q", clampDeviceQuery(query));
  if (status !== "all") params.set("status", status);
  if (company) params.set("company", company);
  if (tags.length) {
    params.set("tags", tags.slice(0, MAX_FILTER_TAGS).join(","));
    if (tagMatch === "all") params.set("tag_match", "all");
  }
  writeFieldFilter(params, field ?? null);
  if (sort && !isDefaultSort(sort)) params.set("sort", `${sort.descending ? "-" : ""}${sort.key}`);
  const search = params.toString();
  return search ? `?${search}` : "";
}

type Searchable = Pick<Agent, "id" | "name" | "system" | "tag_ids" | "agent_version">;
const NO_TAGS: readonly Tag[] = [];
// Both keys are immutable store snapshots. Replacing a device or changing a
// tag invalidates its text. Neither the old fleet nor its text stays pinned.
const searches = new WeakMap<readonly Tag[], { names: ReturnType<typeof tagLookup>; text: WeakMap<Searchable, string> }>();

// What the search box matches: the device's name, ID, tags' names and Agent
// version, and from its system information its operating system,
// manufacturer, model, serial number and IP addresses.
export function searchText(agent: Searchable, tags: readonly Tag[] = NO_TAGS) {
  let index = searches.get(tags);
  if (!index) {
    index = { names: tagLookup(tags), text: new WeakMap() };
    searches.set(tags, index);
  }
  const cached = index.text.get(agent);
  if (cached !== undefined) return cached;
  const system = agent.system;
  const parts = [agent.name, agent.id, ...index.names(agent.tag_ids).map((tag) => tag.name), agent.agent_version ?? ""];
  if (system) {
    parts.push(system.os, system.manufacturer ?? "", system.model ?? "", system.serial_number ?? "", system.public_ip ?? "", ...system.ip_addresses);
  }
  const text = parts.join("\n").toLowerCase();
  index.text.set(agent, text);
  return text;
}

// `tags` are the inventory's, whose names the search matches. With a field
// filter, `fieldMatches` holds the IDs of the devices the server found it
// matches; none match until it has answered.
export function filterAgents<T extends Pick<Agent, "id" | "name" | "connected" | "company_id" | "system" | "tag_ids"> & Partial<Pick<Agent, "maintenance">>>(agents: readonly T[], filters: DeviceFilters, tags: readonly Tag[] = NO_TAGS, fieldMatches: ReadonlySet<string> | null = null) {
  const { query, status, company, tagMatch } = filters;
  const search = query.trim().toLowerCase();
  return agents.filter((agent) => {
    const matchesStatus = status === "all"
      || (status === "maintenance" ? Boolean(agent.maintenance?.current) : status === "online" ? agent.connected : !agent.connected);
    const matchesCompany = !company || (company === NO_COMPANY ? !agent.company_id : agent.company_id === company);
    const matchesField = !filters.field || (fieldMatches?.has(agent.id) ?? false);
    return matchesStatus && matchesCompany && matchesField && hasTags(agent, filters.tags, tagMatch)
      && (!search || searchText(agent, tags).includes(search));
  });
}
