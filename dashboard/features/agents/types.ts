/** The operating system a device's Agent runs on. */
export type DevicePlatform = "windows" | "macos" | "linux";

export const PLATFORM_LABELS: Record<DevicePlatform, string> = {
  windows: "Windows",
  macos: "macOS",
  linux: "Linux",
};

/** Only Windows has a background desktop; see docs/background-mode.md. */
export const hasBackgroundDesktop = (agent: Agent) => agent.platform === "windows";

export type Agent = {
  id: string;
  name: string;
  platform: DevicePlatform;
  connected: boolean;
  /** The release an offline Agent went offline to install. */
  updating_to?: string;
  /** The Agent's release, as its last update check reported it. */
  agent_version?: string | null;
  /** The company the device belongs to, or null for none. */
  company_id?: string | null;
  /** The device's tags' IDs. */
  tag_ids?: string[];
  /** The current revision of the device's notes; 0 without notes. */
  notes_revision?: number;
  /** When the device enrolled. */
  created_at?: number;
  /** The device list's summary of its latest system information, once it sent one. */
  system?: SystemSummary | null;
  /** Its maintenance, with a window in force or to come; see docs/maintenance-windows.md. */
  maintenance?: DeviceMaintenance | null;
};

/** What a device's maintenance lets run of its scheduled automation. */
export type MaintenanceAutomation = "skip" | "scans" | "run";

/** The device's maintenance in force, as presence shows it. */
export type CurrentMaintenance = {
  /** The window in force that lasts longest. */
  window_id: string;
  reason: string;
  /** A person's name, or `policy “…”`. */
  created_by: string;
  starts_at: number;
  /** When it ends as its windows stand; null until someone ends it. */
  ends_at: number | null;
  /** The strictest of the windows in force. */
  automation: MaintenanceAutomation;
  /** How many windows are in force. */
  windows: number;
};

export type DeviceMaintenance = {
  current: CurrentMaintenance | null;
  /** When the next window that hasn't started starts. */
  next_starts_at: number | null;
};

/** What the device list shows and searches from a device's hardware and software. */
export type SystemSummary = {
  /** The operating system's name and version, such as "Windows 11 Pro 24H2". */
  os: string;
  manufacturer: string | null;
  model: string | null;
  serial_number: string | null;
  /** The adapters' addresses, without loopback and link-local ones. */
  ip_addresses: string[];
  /** The address the Agent last connected from. */
  public_ip: string | null;
  /** When the server received the snapshot. */
  received_at: number;
};

export type Company = {
  id: string;
  name: string;
};

/** The colors a tag can have; src/styles/surfaces.css has a light and a dark shade of each. */
export const TAG_COLORS = ["gray", "red", "orange", "amber", "green", "teal", "blue", "purple", "pink"] as const;
export type TagColor = (typeof TAG_COLORS)[number];

export type Tag = {
  id: string;
  name: string;
  color: TagColor;
};

// The devices and the companies and tags they have, as the event socket keeps them.
export type Inventory = {
  agents: Agent[];
  companies: Company[];
  tags: Tag[];
};

export type AgentSnapshot = {
  type: "snapshot";
  revision: number;
  agents: Agent[];
  companies?: Company[];
  tags?: Tag[];
  generated_at_unix_ms: number;
};

export type AgentEvent =
  | AgentSnapshot
  | { type: "agent_upsert"; revision: number; agent: Agent }
  | { type: "agent_deleted"; revision: number; agent_id: string }
  | { type: "company_upsert"; revision: number; company: Company }
  | { type: "company_deleted"; revision: number; company_id: string }
  | { type: "tag_upsert"; revision: number; tag: Tag }
  | { type: "tag_deleted"; revision: number; tag_id: string };

export type AgentDelta = Exclude<AgentEvent, AgentSnapshot>;
