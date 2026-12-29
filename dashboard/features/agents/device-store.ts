// The devices, companies and tags the website holds, and the latest
// resource reading of each online device the page shows. It lives outside
// React so that a change costs what it changed: a device's change moves
// only that device in the list, a reading updates only its device, and
// subscribers hear only of what they follow, at most once a frame however
// many changes arrive. No React or DOM here, so node:test loads it directly.
import type { MetricsReading } from "../metrics/model.ts";
import { compareAgents, compareByName } from "./model.ts";
import type { Agent, AgentDelta, Company, Inventory, Tag } from "./types.ts";

type Listener = () => void;

// Calls `flush` soon. The store asks again only after it ran.
export type Scheduler = (flush: () => void) => void;

// What a subscriber can follow, besides one device or one device's reading:
// `agents` is any device's change (the list and the counts), `ids` a device
// added or removed, and `meta` loading and when anything last changed.
export type Topic = "agents" | "ids" | "companies" | "tags" | "meta";

// `maintenance` counts the devices in maintenance now.
export type DeviceCounts = { total: number; online: number; maintenance: number };

const held = (agent: Agent | undefined) => Number(Boolean(agent?.maintenance?.current));

function sameStrings(a?: readonly string[], b?: readonly string[]) {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

// Comparing the full snapshot by serializing it or enumerating its keys
// costs more than sorting it. Check the fields of each record directly.
function sameDevice(a: Agent, b: Agent): boolean {
  if (a === b) return true;
  if (a.id !== b.id || a.connected !== b.connected || a.name !== b.name || a.platform !== b.platform ||
    a.agent_version !== b.agent_version || a.updating_to !== b.updating_to ||
    a.company_id !== b.company_id || a.notes_revision !== b.notes_revision ||
    a.created_at !== b.created_at || !sameStrings(a.tag_ids, b.tag_ids)) return false;
  const x = a.system;
  const y = b.system;
  if (x !== y && (!x || !y || x.received_at !== y.received_at || x.os !== y.os ||
    x.manufacturer !== y.manufacturer || x.model !== y.model || x.serial_number !== y.serial_number ||
    x.public_ip !== y.public_ip || !sameStrings(x.ip_addresses, y.ip_addresses))) return false;
  if (a.maintenance === b.maintenance) return true;
  if (!a.maintenance || !b.maintenance || a.maintenance.next_starts_at !== b.maintenance.next_starts_at) return false;
  const left = a.maintenance.current;
  const right = b.maintenance.current;
  if (!left || !right) return left === right;
  return left.window_id === right.window_id && left.reason === right.reason &&
    left.created_by === right.created_by && left.starts_at === right.starts_at && left.ends_at === right.ends_at &&
    left.automation === right.automation && left.windows === right.windows;
}

// The devices by ID as they are now; a new lookup once any changed.
export type DeviceLookup = { get(id: string): Agent | undefined };

type Options = {
  schedule?: Scheduler;
  // For tests, to count the work done.
  compare?: (left: Agent, right: Agent) => number;
  now?: () => number;
};

// Hidden tabs run no animation frames, so a timer stands in for them: a few
// times a second at most, and browsers slow it further.
const HIDDEN_FLUSH_MS = 250;

// The next frame while the tab is shown, or the timer while it is hidden,
// whichever comes first. Touches the browser only when called, so importing
// this module while prerendering is safe.
export const frameScheduler: Scheduler = (flush) => {
  let done = false;
  const run = () => {
    if (done) return;
    done = true;
    cancelAnimationFrame(frame);
    clearTimeout(timer);
    flush();
  };
  const frame = requestAnimationFrame(run);
  const timer = setTimeout(run, HIDDEN_FLUSH_MS);
};

// Up to this many devices changed since the list was last read are moved one
// at a time; more, as when a fleet reconnects, are sorted and merged in one
// pass over the list.
const MOVE_LIMIT = 64;

// The index of the first item in `sorted` not before `item`.
function lowerBound<T>(sorted: readonly T[], item: T, compare: (left: T, right: T) => number) {
  let low = 0;
  let high = sorted.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if (compare(sorted[middle], item) < 0) low = middle + 1;
    else high = middle;
  }
  return low;
}

function merge<T>(left: readonly T[], right: readonly T[], compare: (left: T, right: T) => number) {
  const merged: T[] = [];
  let i = 0;
  let j = 0;
  while (i < left.length && j < right.length) merged.push(compare(right[j], left[i]) < 0 ? right[j++] : left[i++]);
  while (i < left.length) merged.push(left[i++]);
  while (j < right.length) merged.push(right[j++]);
  return merged;
}

// A sorted list of named items with `item` in place of the one with its ID.
function upsertNamed<T extends Company | Tag>(items: readonly T[], item: T) {
  const next = items.filter((candidate) => candidate.id !== item.id);
  next.splice(lowerBound(next, item, compareByName), 0, item);
  return next;
}

export class DeviceStore {
  #schedule: Scheduler;
  #compare: (left: Agent, right: Agent) => number;
  #now: () => number;

  #agents = new Map<string, Agent>();
  // The list in the order it is shown, as last read, and the devices changed
  // since: each one's entry in that list, or null if it has none. The list
  // is brought up to date when it is next read.
  #order: readonly Agent[] = [];
  #moved = new Map<string, Agent | null>();
  #online = 0;
  #maintenance = 0;
  #counts: DeviceCounts = { total: 0, online: 0, maintenance: 0 };
  #lookup: DeviceLookup | null = null;
  #companies: readonly Company[] = [];
  #tags: readonly Tag[] = [];
  #loaded = false;
  #updatedAt: number | null = null;
  #lastUpdated: Date | null = null;
  // Only online devices' readings, and only of the devices the event socket
  // watches; one going offline or away, or no longer watched, takes its own.
  #readings = new Map<string, MetricsReading>();
  // What the event socket was last told to watch: its readings are live.
  #watched: ReadonlySet<string> = new Set();
  // Hear when the devices whose reading is shown change.
  #readersListeners = new Set<Listener>();

  #listeners = new Map<Topic, Set<Listener>>();
  #deviceListeners = new Map<string, Set<Listener>>();
  #readingListeners = new Map<string, Set<Listener>>();
  #changedTopics = new Set<Topic>();
  #changedDevices = new Set<string>();
  #changedReadings = new Set<string>();
  #scheduled = false;

  constructor({ schedule = frameScheduler, compare = compareAgents, now = Date.now }: Options = {}) {
    this.#schedule = schedule;
    this.#compare = compare;
    this.#now = now;
  }

  // Refreshes and reconnects can deliver the whole fleet again. Keep the
  // identities of unchanged devices and lists, so a fresh snapshot alone
  // won't invalidate every row, search, picker and thumbnail.
  replace({ agents, companies, tags }: Inventory) {
    const topics: Topic[] = [];
    this.#replaceDevices(agents, topics);
    const sortedCompanies = [...companies].sort(compareByName);
    const sortedTags = [...tags].sort(compareByName);
    if (sortedCompanies.length !== this.#companies.length ||
      sortedCompanies.some((company, i) => company.id !== this.#companies[i].id || company.name !== this.#companies[i].name)) {
      this.#companies = sortedCompanies;
      topics.push("companies");
    }
    if (sortedTags.length !== this.#tags.length ||
      sortedTags.some((tag, i) => tag.id !== this.#tags[i].id || tag.name !== this.#tags[i].name || tag.color !== this.#tags[i].color)) {
      this.#tags = sortedTags;
      topics.push("tags");
    }
    this.#loaded = true;
    this.#changed(...topics);
  }

  // Map iteration follows insertion order. If the server sent exactly the
  // same list, we can usually tell in one pass without building a new map.
  #matchesSnapshot(agents: readonly Agent[]) {
    if (agents.length !== this.#agents.size) return false;
    let index = 0;
    for (const previous of this.#agents.values()) {
      if (!sameDevice(previous, agents[index++])) return false;
    }
    return true;
  }

  #replaceDevices(agents: readonly Agent[], topics: Topic[]) {
    if (this.#matchesSnapshot(agents)) return;
    const next = new Map<string, Agent>();
    let changed = false;
    let added = false;
    for (const agent of agents) {
      const previous = this.#agents.get(agent.id);
      if (previous && sameDevice(previous, agent)) next.set(agent.id, previous);
      else {
        next.set(agent.id, agent);
        changed = true;
        if (!previous) added = true;
      }
    }
    const idsChanged = added || next.size !== this.#agents.size;
    if (changed || idsChanged) {
      for (const id of this.#deviceListeners.keys()) {
        if (this.#agents.get(id) !== next.get(id)) this.#changedDevices.add(id);
      }
      this.#agents = next;
      // Browser collation can differ from the server's order.
      this.#order = [...next.values()].sort(this.#compare);
      this.#moved.clear();
      this.#online = 0;
      this.#maintenance = 0;
      for (const agent of this.#order) {
        if (agent.connected) this.#online++;
        this.#maintenance += held(agent);
      }
      for (const id of this.#readings.keys()) {
        if (!next.get(id)?.connected) this.#dropReading(id);
      }
      topics.push("agents");
      if (idsChanged) topics.push("ids");
    }
  }

  // One change, in revision order.
  apply(change: AgentDelta) {
    switch (change.type) {
      case "agent_upsert":
        this.#upsert(change.agent);
        break;
      case "agent_deleted":
        this.#delete(change.agent_id);
        break;
      case "company_upsert":
        this.#companies = upsertNamed(this.#companies, change.company);
        this.#changed("companies");
        break;
      case "company_deleted":
        this.#companies = this.#companies.filter((company) => company.id !== change.company_id);
        this.#changed("companies");
        break;
      case "tag_upsert":
        this.#tags = upsertNamed(this.#tags, change.tag);
        this.#changed("tags");
        break;
      case "tag_deleted":
        this.#tags = this.#tags.filter((tag) => tag.id !== change.tag_id);
        this.#changed("tags");
        break;
    }
  }

  // The latest readings of the watched devices that reported. A device that
  // is offline, not yet known, or not watched has none: the server sends
  // every watched device's reading again after each snapshot, and at once
  // when it starts watching one. A reading of a device no longer watched,
  // sent before the socket heard so, is dropped.
  applyReadings(readings: readonly MetricsReading[]) {
    for (const reading of readings) {
      const id = reading.device_id;
      if (!this.#watched.has(id) || !this.#agents.get(id)?.connected) continue;
      this.#readings.set(id, reading);
      if (this.#readingListeners.has(id)) this.#changedReadings.add(id);
    }
    this.#request();
  }

  // Forgets everything, for sign-out and the session lock.
  clear() {
    this.#agents = new Map();
    this.#order = [];
    this.#moved = new Map();
    this.#online = 0;
    this.#maintenance = 0;
    this.#companies = [];
    this.#tags = [];
    this.#loaded = false;
    this.#updatedAt = null;
    this.#readings = new Map();
    this.#lookup = null;
    for (const id of this.#deviceListeners.keys()) this.#changedDevices.add(id);
    for (const id of this.#readingListeners.keys()) this.#changedReadings.add(id);
    this.#changedTopics.add("agents").add("ids").add("companies").add("tags").add("meta");
    this.#request();
  }

  get(id: string): Agent | undefined {
    return this.#agents.get(id);
  }

  has(id: string) {
    return this.#agents.has(id);
  }

  // Every device, in the order the list shows them. The same array until a
  // device changes.
  agents(): readonly Agent[] {
    if (this.#moved.size) this.#sort();
    return this.#order;
  }

  // For pages that look up the devices they show, such as by name or
  // whether they're online, and redraw when any changes, without a map of
  // their own.
  lookup(): DeviceLookup {
    if (!this.#lookup) {
      const agents = this.#agents;
      this.#lookup = { get: (id) => agents.get(id) };
    }
    return this.#lookup;
  }

  counts(): DeviceCounts {
    const total = this.#agents.size;
    if (this.#counts.total !== total || this.#counts.online !== this.#online || this.#counts.maintenance !== this.#maintenance) {
      this.#counts = { total, online: this.#online, maintenance: this.#maintenance };
    }
    return this.#counts;
  }

  companies(): readonly Company[] {
    return this.#companies;
  }

  tags(): readonly Tag[] {
    return this.#tags;
  }

  // Whether a snapshot or a loaded list has arrived since the store was
  // made or cleared.
  loaded() {
    return this.#loaded;
  }

  lastUpdated(): Date | null {
    if (this.#updatedAt === null) return null;
    if (this.#lastUpdated?.getTime() !== this.#updatedAt) this.#lastUpdated = new Date(this.#updatedAt);
    return this.#lastUpdated;
  }

  reading(id: string): MetricsReading | undefined {
    return this.#readings.get(id);
  }

  subscribe(topic: Topic, listener: Listener) {
    return listen(this.#listeners, topic, listener);
  }

  subscribeDevice(id: string, listener: Listener) {
    return listen(this.#deviceListeners, id, listener);
  }

  subscribeReading(id: string, listener: Listener) {
    const first = !this.#readingListeners.has(id);
    const unsubscribe = listen(this.#readingListeners, id, listener);
    if (first) this.#readersChanged();
    return () => {
      unsubscribe();
      if (!this.#readingListeners.has(id)) this.#readersChanged();
    };
  }

  // The devices whose reading something on the page shows: what the event
  // socket is asked to watch.
  readers(): Iterable<string> {
    return this.#readingListeners.keys();
  }

  // Hears at once, not once a frame, when a device gains its first reading
  // subscriber or loses its last.
  subscribeReaders(listener: Listener) {
    this.#readersListeners.add(listener);
    return () => {
      this.#readersListeners.delete(listener);
    };
  }

  // The devices the event socket was just told to watch. Any other
  // device's reading is no longer live, so it is dropped rather than shown
  // as current later.
  watching(devices: ReadonlySet<string>) {
    this.#watched = devices;
    for (const id of this.#readings.keys()) {
      if (!devices.has(id)) this.#dropReading(id);
    }
    this.#request();
  }

  #readersChanged() {
    for (const listener of [...this.#readersListeners]) listener();
  }

  #upsert(agent: Agent) {
    const previous = this.#agents.get(agent.id);
    if (!this.#moved.has(agent.id)) this.#moved.set(agent.id, previous ?? null);
    this.#agents.set(agent.id, agent);
    this.#online += Number(agent.connected) - Number(previous?.connected ?? false);
    this.#maintenance += held(agent) - held(previous);
    if (!agent.connected) this.#dropReading(agent.id);
    if (this.#deviceListeners.has(agent.id)) this.#changedDevices.add(agent.id);
    if (previous) this.#changed("agents");
    else this.#changed("agents", "ids");
  }

  #delete(id: string) {
    const previous = this.#agents.get(id);
    if (!previous) return;
    if (!this.#moved.has(id)) this.#moved.set(id, previous);
    this.#agents.delete(id);
    if (previous.connected) this.#online--;
    this.#maintenance -= held(previous);
    this.#dropReading(id);
    if (this.#deviceListeners.has(id)) this.#changedDevices.add(id);
    this.#changed("agents", "ids");
  }

  #dropReading(id: string) {
    if (this.#readings.delete(id) && this.#readingListeners.has(id)) this.#changedReadings.add(id);
  }

  // Brings the list up to date with the devices changed since it was read,
  // as a new array so subscribers see that it changed.
  #sort() {
    const moved = this.#moved;
    this.#moved = new Map();
    if (moved.size > MOVE_LIMIT) {
      const kept = this.#order.filter((agent) => !moved.has(agent.id));
      const changed: Agent[] = [];
      for (const id of moved.keys()) {
        const agent = this.#agents.get(id);
        if (agent) changed.push(agent);
      }
      this.#order = merge(kept, changed.sort(this.#compare), this.#compare);
      return;
    }
    const order = this.#order.slice();
    for (const [id, previous] of moved) {
      const agent = this.#agents.get(id);
      let at = previous ? lowerBound(order, previous, this.#compare) : -1;
      // Only if two IDs collate as equal.
      if (previous && order[at] !== previous) at = order.indexOf(previous);
      // A change that leaves the device where it was, such as new tags.
      if (agent && previous && this.#compare(agent, previous) === 0) {
        order[at] = agent;
        continue;
      }
      if (previous) order.splice(at, 1);
      if (agent) order.splice(lowerBound(order, agent, this.#compare), 0, agent);
    }
    this.#order = order;
  }

  #changed(...topics: Topic[]) {
    for (const topic of topics) this.#changedTopics.add(topic);
    if (topics.includes("agents")) this.#lookup = null;
    this.#changedTopics.add("meta");
    this.#updatedAt = this.#now();
    this.#request();
  }

  #request() {
    if (this.#scheduled) return;
    if (!this.#changedTopics.size && !this.#changedDevices.size && !this.#changedReadings.size) return;
    this.#scheduled = true;
    this.#schedule(this.#flush);
  }

  #flush = () => {
    this.#scheduled = false;
    const topics = this.#changedTopics;
    const devices = this.#changedDevices;
    const readings = this.#changedReadings;
    this.#changedTopics = new Set();
    this.#changedDevices = new Set();
    this.#changedReadings = new Set();
    for (const topic of topics) notify(this.#listeners.get(topic));
    for (const id of devices) notify(this.#deviceListeners.get(id));
    for (const id of readings) notify(this.#readingListeners.get(id));
  };
}

function listen<K>(listeners: Map<K, Set<Listener>>, key: K, listener: Listener) {
  let set = listeners.get(key);
  if (!set) {
    set = new Set();
    listeners.set(key, set);
  }
  set.add(listener);
  return () => {
    set.delete(listener);
    if (!set.size && listeners.get(key) === set) listeners.delete(key);
  };
}

function notify(listeners: Set<Listener> | undefined) {
  if (!listeners) return;
  for (const listener of [...listeners]) listener();
}
