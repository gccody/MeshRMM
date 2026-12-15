// Devices' security posture as the API returns it, and the words the website
// puts it in. Imports carry the .ts extension so node:test can load this
// module directly.

export type AntivirusProduct = {
  name: string;
  enabled: boolean;
  real_time_protection: boolean | null;
  definitions_up_to_date: boolean | null;
  definitions_version: string | null;
  definitions_updated_at_unix_ms: number | null;
};

export type FirewallProfile = { name: string; enabled: boolean };
export type Firewall = { product: string | null; profiles: FirewallProfile[] };

export type EncryptionStatus = "encrypted" | "encrypting" | "decrypting" | "suspended" | "unencrypted";

export type VolumeEncryption = {
  volume: string;
  system: boolean;
  status: EncryptionStatus;
  method: string | null;
  // The recovery keys the Agent made and escrowed itself (MeshRMM's LUKS
  // key), by ID; absent when there are none.
  escrowed_key_ids?: string[];
  // Why the volume has no escrowed recovery key, when the Agent couldn't
  // make or escrow one.
  escrow_problem?: string | null;
};

// A recovery key the device reported: never its value, which is revealed
// on its own.
export type RecoveryKeyInfo = {
  key_id: string;
  volume: string;
  first_reported_at: number;
  // When the volume stopped reporting it; it is kept, as an old disk image
  // may still need it.
  removed_at: number | null;
};

// `GET /v1/agents/{id}/security`. A part that couldn't be read is null.
export type DevicePosture = {
  device_id: string;
  collected_at: number;
  received_at: number;
  antivirus: AntivirusProduct[] | null;
  firewall: Firewall | null;
  encryption: VolumeEncryption[] | null;
  local_administrators: string[] | null;
  secure_boot: boolean | null;
  problems: string[];
  recovery_keys: RecoveryKeyInfo[];
};

// `POST /v1/agents/{id}/recovery-keys/{key_id}/reveal`.
export type RevealedKey = { key_id: string; volume: string; key: string };

// A device in `GET /v1/security`. A state is null until the device reports
// that part.
export type SecurityRow = {
  device_id: string;
  device_name: string;
  platform: string;
  company_id: string | null;
  received_at: number | null;
  collected_at: number | null;
  antivirus: "protected" | "unprotected" | null;
  definitions_updated_at: number | null;
  firewall: "on" | "off" | null;
  encryption: "encrypted" | "unencrypted" | null;
  secure_boot: boolean | null;
  antivirus_products: { name: string; protects: boolean }[];
  unencrypted_volumes: { volume: string; status: EncryptionStatus }[];
  firewall_off: string[];
};

export type SecurityCounts = {
  devices: number;
  reported: number;
  antivirus_unprotected: number;
  firewall_off: number;
  unencrypted: number;
};

export type SecurityPage = { devices: SecurityRow[]; matching: number; counts: SecurityCounts };

export const ENCRYPTION_LABELS: Record<EncryptionStatus, string> = {
  encrypted: "Encrypted",
  encrypting: "Encrypting",
  decrypting: "Decrypting",
  suspended: "Suspended",
  unencrypted: "Not encrypted",
};

// Whether a volume counts as encrypted: encrypting already protects what
// it has done, and the alert waits for it.
export const countsAsEncrypted = (status: EncryptionStatus) => status === "encrypted" || status === "encrypting";

// A volume's recovery key in a few words: whether the server holds one in
// use for it, or else why not; null when there's nothing to say, as for a
// volume that isn't encrypted.
export function recoveryKeyState(volume: VolumeEncryption, keys: RecoveryKeyInfo[]): { escrowed: boolean; text: string } | null {
  const escrowedIds = volume.escrowed_key_ids ?? [];
  const held = keys.some((key) => key.removed_at === null && (key.volume === volume.volume || escrowedIds.includes(key.key_id)));
  if (held) return { escrowed: true, text: "Escrowed" };
  if (volume.escrow_problem) return { escrowed: false, text: volume.escrow_problem };
  if (escrowedIds.length > 0) return { escrowed: false, text: "Being replaced: the server doesn’t hold this key." };
  return null;
}

// Whether a product protects the device: on, and not with real-time
// protection turned off.
export const protects = (product: AntivirusProduct) => product.enabled && product.real_time_protection !== false;

// "On", "Real-time protection off" or "Off".
export function antivirusState(product: AntivirusProduct) {
  if (!product.enabled) return "Off";
  return product.real_time_protection === false ? "Real-time protection off" : "On";
}

export const firewallOn = (firewall: Firewall) => firewall.profiles.length > 0 && firewall.profiles.every((profile) => profile.enabled);

// The firewall in a few words: "On", "Off", or "Off for Public".
export function firewallSummary(firewall: Firewall) {
  if (firewallOn(firewall)) return "On";
  const off = firewall.profiles.filter((profile) => !profile.enabled).map((profile) => profile.name);
  if (!firewall.profiles.length || off.length === firewall.profiles.length) return "Off";
  return `Off for ${off.join(", ")}`;
}

// How old definitions are, in whole days.
export const definitionsAgeDays = (updatedAt: number, now = Date.now()) => Math.max(0, Math.floor((now - updatedAt) / 86_400_000));

// The fleet page's filters: each state, "unknown" for devices that haven't
// reported it, or "" for any; definitions older than this many days, or "".
export type SecurityFilters = {
  query: string;
  company: string;
  tag: string;
  antivirus: "" | "protected" | "unprotected" | "unknown";
  firewall: "" | "on" | "off" | "unknown";
  encryption: "" | "encrypted" | "unencrypted" | "unknown";
  definitionsOlderThanDays: string;
};

export const MAX_SECURITY_QUERY_LENGTH = 200;
export const SECURITY_PAGE_SIZE = 100;
export const MAX_DEFINITIONS_DAYS = 365;

const oneOf = <T extends string>(value: string | null | undefined, choices: readonly T[]): T | "" =>
  choices.includes(value as T) ? (value as T) : "";

export function parseSecurityFilters(params: { get(name: string): string | null } | null | undefined): SecurityFilters {
  const days = Number(params?.get("days") ?? "");
  return {
    query: (params?.get("q") ?? "").slice(0, MAX_SECURITY_QUERY_LENGTH),
    company: params?.get("company") ?? "",
    tag: params?.get("tag") ?? "",
    antivirus: oneOf(params?.get("antivirus"), ["protected", "unprotected", "unknown"] as const),
    firewall: oneOf(params?.get("firewall"), ["on", "off", "unknown"] as const),
    encryption: oneOf(params?.get("encryption"), ["encrypted", "unencrypted", "unknown"] as const),
    definitionsOlderThanDays: Number.isInteger(days) && days >= 1 && days <= MAX_DEFINITIONS_DAYS ? String(days) : "",
  };
}

// The page's address: the filters that are set.
export function securityParams(filters: SecurityFilters) {
  const params = new URLSearchParams();
  if (filters.query.trim()) params.set("q", filters.query.trim().slice(0, MAX_SECURITY_QUERY_LENGTH));
  if (filters.company) params.set("company", filters.company);
  if (filters.tag) params.set("tag", filters.tag);
  if (filters.antivirus) params.set("antivirus", filters.antivirus);
  if (filters.firewall) params.set("firewall", filters.firewall);
  if (filters.encryption) params.set("encryption", filters.encryption);
  if (filters.definitionsOlderThanDays) params.set("days", filters.definitionsOlderThanDays);
  return params;
}

// The filters a list is loaded for, as one string to compare.
export const securityKey = (filters: SecurityFilters) => securityParams(filters).toString();

// `GET /v1/security` for the filters' page from `offset`.
export function securityPagePath(filters: SecurityFilters, offset: number, limit = SECURITY_PAGE_SIZE) {
  const params = securityParams(filters);
  const days = params.get("days");
  params.delete("days");
  if (days) params.set("definitions_older_than_days", days);
  params.set("limit", String(limit));
  if (offset > 0) params.set("offset", String(offset));
  return `/v1/security?${params}`;
}

export const securityRowId = (row: SecurityRow) => row.device_id;
