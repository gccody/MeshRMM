// The Server page's settings, as GET /v1/server has them, and the forms that
// edit them: what each shows, and the changes it sends. The server tries every
// change before it saves it, so the forms only check what they must.

// A file or secret a setting uses: the path of one on the server, one
// uploaded before, which the server never sends back, or one to upload.
export type StoredFile = string | { uploaded: true };
export type FileValue = StoredFile | { text: string } | { base64: string };

export type Tls =
  | { mode: "self_signed" }
  | { mode: "acme"; domains?: string[]; contact_email?: string; directory_url?: string }
  | { mode: "files"; cert_path: FileValue; key_path: FileValue }
  | { mode: "proxy"; trusted_proxies?: string[] };

export type S3 = {
  bucket: string;
  region?: string;
  endpoint?: string;
  prefix?: string;
  access_key_id: string;
  secret_access_key_file: FileValue;
};

export type BackupTarget = { passphrase_file: FileValue; directory?: string; s3?: S3 };

export type AuditOutput = {
  file?: string;
  syslog?: string;
  framing?: "octet_counting" | "newline";
  ca_file?: FileValue;
  certificate?: FileValue;
  private_key?: FileValue;
};

export type MacosSigning = { certificate: FileValue; certificate_password_file: FileValue; notary_api_key?: FileValue };

export type TrustedSigning = {
  endpoint: string;
  account: string;
  certificate_profile: string;
  tenant_id: string;
  client_id: string;
  client_secret_file: FileValue;
  authority?: string;
};

export type WindowsSigning = {
  certificate?: FileValue;
  certificate_password_file?: FileValue;
  private_key?: FileValue;
  trusted_signing?: TrustedSigning;
  timestamp_url?: string;
  timestamp_roots?: FileValue;
};

export type Settings = {
  public_url?: string;
  tls?: Tls;
  "http.listen"?: string;
  "turn.enabled"?: boolean;
  "turn.host"?: string;
  "turn.public_ip"?: string;
  "turn.listen"?: string;
  "turn.relay_port_min"?: number;
  "turn.relay_port_max"?: number;
  "turn.blocked_peers"?: string[];
  "remote.idle_timeout_seconds"?: number;
  "toolbox.max_file_bytes"?: number;
  "downloads.macos_signing"?: MacosSigning;
  "downloads.windows_signing"?: WindowsSigning;
  backups?: BackupTarget;
  "database.max_connections"?: number;
  "database.acquire_timeout_seconds"?: number;
  "database.write_timeout_seconds"?: number;
  "log.level"?: string;
  "log.format"?: "text" | "json";
} & { [output: `audit_export.${string}`]: AuditOutput };

export type SettingName = keyof Settings;

// A setting's new value, or null for its default.
export type Changes = { [Name in SettingName]?: Settings[Name] | null };

export type SigningState = { state: "running" } | { state: "signed" } | { state: "failed"; error: string };

export type TurnState =
  | { state: "disabled" }
  | { state: "needs_address" }
  | { state: "running"; host: string; listen: string; public_ip: string; sessions: number }
  | { state: "failed"; error: string };

export type ServerPage = {
  revision: string;
  settings: Settings;
  // What sets those the website can't change, in words.
  locked: Partial<Record<SettingName, string>>;
  defaults: Settings;
  status: {
    version: string;
    started_at: number;
    listening: string | null;
    connection: { host: string | null; tls: boolean; proxy: string | null };
    public_url: string | null;
    certificate: { self_signed: boolean; error: string | null; names: string[]; expires_at: number | null };
    turn: TurnState;
    release: string | null;
    macos_signing: SigningState | null;
    windows_signing: SigningState | null;
    database: { backend: "sqlite" | "postgres"; data_dir: string };
    refused: { at: number; error: string } | null;
  };
};

// PUT /v1/server
export type SaveResult = { saved: boolean; warnings: string[]; public_url: string | null };

// Whether the server is getting something ready that the page shows: its
// certificate, signed builds, or a relay it tries again.
export function isWorking({ settings, status }: Pick<ServerPage, "settings" | "status">) {
  return (settings.tls?.mode === "acme" && status.certificate.self_signed)
    || status.windows_signing?.state === "running" || status.macos_signing?.state === "running"
    || status.turn.state === "failed";
}

const text = (value: string) => value.trim() || null;

// The entries of a list typed with commas, spaces or lines between them.
export const parseList = (value: string) => value.split(/[\s,]+/u).filter(Boolean);

// The number typed; null, the default, for an empty field.
const number = (value: string, factor = 1) => (value.trim() === "" ? null : Math.round(Number(value) * factor));

const shown = (value: string | number | undefined, factor = 1) =>
  value === undefined ? "" : typeof value === "number" ? String(Number((value / factor).toFixed(3))) : value;

// Without the fields left empty.
function compact<T extends object>(fields: { [Key in keyof T]: T[Key] | null | undefined }): T {
  return Object.fromEntries(Object.entries(fields).filter(([, value]) => (
    value !== null && value !== undefined && !(Array.isArray(value) && value.length === 0)
  ))) as T;
}

const canonical = (value: unknown): string => JSON.stringify(value, (_key, field: unknown) => (
  field && typeof field === "object" && !Array.isArray(field)
    ? Object.fromEntries(Object.entries(field).sort(([a], [b]) => a.localeCompare(b)))
    : field
));

// What differs from the saved settings, without those set elsewhere.
export function changedOnly(changes: Changes, page: Pick<ServerPage, "settings" | "locked">): Changes {
  return Object.fromEntries(Object.entries(changes).filter(([name, value]) => (
    !page.locked[name as SettingName] && canonical(value) !== canonical(page.settings[name as SettingName] ?? null)
  ))) as Changes;
}

// ── Address and HTTPS ──

export type AddressDraft = {
  publicUrl: string;
  mode: Tls["mode"];
  email: string;
  domains: string;
  directoryUrl: string;
  certificate: FileValue | null;
  key: FileValue | null;
  proxies: string;
  listen: string;
};

const LOOPBACK_PROXIES = ["127.0.0.1/32", "::1/128"];

// Whether `origin` could be a server's address for good: one with a name.
export function isLastingOrigin(origin: string) {
  if (!URL.canParse(origin)) return false;
  const { hostname, protocol } = new URL(origin);
  return protocol === "https:" && hostname.includes(".") && !/^[\d.]+$/u.test(hostname) && !hostname.startsWith("[");
}

// On a new server, the form starts with what this visit suggests: the address
// the website was opened at, and whether a proxy stands in front.
export function addressDraft(page: ServerPage, origin: string): AddressDraft {
  const { settings, status } = page;
  const { connection } = status;
  const suggested: Tls = connection.tls ? { mode: "acme" } : { mode: "proxy" };
  const tls = settings.tls ?? (settings.public_url ? { mode: "self_signed" } : suggested);
  const detected = connection.proxy && !LOOPBACK_PROXIES.includes(connection.proxy) ? [connection.proxy] : [];
  return {
    publicUrl: settings.public_url?.replace(/\/$/u, "") ?? (isLastingOrigin(origin) ? origin : ""),
    mode: tls.mode,
    email: tls.mode === "acme" ? tls.contact_email ?? "" : "",
    domains: tls.mode === "acme" ? (tls.domains ?? []).join("\n") : "",
    directoryUrl: tls.mode === "acme" ? tls.directory_url ?? "" : "",
    certificate: tls.mode === "files" ? tls.cert_path : null,
    key: tls.mode === "files" ? tls.key_path : null,
    proxies: ((tls.mode === "proxy" ? tls.trusted_proxies : undefined) ?? [...LOOPBACK_PROXIES, ...detected]).join("\n"),
    listen: settings["http.listen"] ?? "",
  };
}

// The address as an origin: a bare name gets https://.
export function normalizeAddress(value: string) {
  const address = value.trim().replace(/\/+$/u, "");
  return address && !/^[a-z]+:\/\//iu.test(address) ? `https://${address}` : address;
}

export function addressProblem(draft: AddressDraft) {
  const address = normalizeAddress(draft.publicUrl);
  if (!address) return draft.mode === "self_signed" ? null : "Enter the server's address.";
  if (!URL.canParse(address)) return "Enter an address such as https://rmm.example.com.";
  if (draft.mode === "files" && (!draft.certificate || !draft.key)) return "Choose the certificate and its private key.";
  if (draft.mode === "proxy" && !parseList(draft.proxies).length) return "Enter the reverse proxy's address.";
  return null;
}

export function addressChanges(draft: AddressDraft): Changes {
  let tls: Tls | null = null;
  if (draft.mode === "acme") {
    tls = compact<Extract<Tls, { mode: "acme" }>>({ mode: "acme", domains: parseList(draft.domains), contact_email: text(draft.email), directory_url: text(draft.directoryUrl) });
  } else if (draft.mode === "files" && draft.certificate && draft.key) {
    tls = { mode: "files", cert_path: draft.certificate, key_path: draft.key };
  } else if (draft.mode === "proxy") {
    tls = { mode: "proxy", trusted_proxies: parseList(draft.proxies) };
  }
  return { public_url: normalizeAddress(draft.publicUrl) || null, tls, "http.listen": text(draft.listen) };
}

// ── Remote sessions ──

export type RelayDraft = { enabled: boolean; host: string; publicIp: string; listen: string; portMin: string; portMax: string; blocked: string; idleMinutes: string };

export function relayDraft({ settings, defaults }: ServerPage): RelayDraft {
  return {
    enabled: settings["turn.enabled"] ?? defaults["turn.enabled"] ?? true,
    host: settings["turn.host"] ?? "",
    publicIp: settings["turn.public_ip"] ?? "",
    listen: settings["turn.listen"] ?? "",
    portMin: shown(settings["turn.relay_port_min"]),
    portMax: shown(settings["turn.relay_port_max"]),
    blocked: (settings["turn.blocked_peers"] ?? []).join("\n"),
    idleMinutes: shown(settings["remote.idle_timeout_seconds"], 60),
  };
}

export function relayChanges(draft: RelayDraft): Changes {
  const blocked = parseList(draft.blocked);
  return {
    "turn.enabled": draft.enabled ? null : false,
    "turn.host": text(draft.host),
    "turn.public_ip": text(draft.publicIp),
    "turn.listen": text(draft.listen),
    "turn.relay_port_min": number(draft.portMin),
    "turn.relay_port_max": number(draft.portMax),
    "turn.blocked_peers": blocked.length ? blocked : null,
    "remote.idle_timeout_seconds": number(draft.idleMinutes, 60),
  };
}

// ── Backups ──

export type BackupsDraft = {
  enabled: boolean;
  passphrase: FileValue | null;
  toDirectory: boolean;
  directory: string;
  toBucket: boolean;
  bucket: string;
  region: string;
  endpoint: string;
  prefix: string;
  accessKeyId: string;
  secret: FileValue | null;
};

export function backupsDraft({ settings }: Pick<ServerPage, "settings">): BackupsDraft {
  const saved = settings.backups;
  return {
    enabled: Boolean(saved),
    passphrase: saved?.passphrase_file ?? null,
    toDirectory: Boolean(saved?.directory),
    directory: saved?.directory ?? "",
    toBucket: saved ? Boolean(saved.s3) : true,
    bucket: saved?.s3?.bucket ?? "",
    region: saved?.s3?.region ?? "",
    endpoint: saved?.s3?.endpoint ?? "",
    prefix: saved?.s3?.prefix ?? "",
    accessKeyId: saved?.s3?.access_key_id ?? "",
    secret: saved?.s3?.secret_access_key_file ?? null,
  };
}

// The server's shortest passphrase.
export const MIN_PASSPHRASE_LENGTH = 12;

export function backupsProblem(draft: BackupsDraft) {
  if (!draft.enabled) return null;
  if (!draft.toDirectory && !draft.toBucket) return "Choose where backups go.";
  if (draft.toDirectory && !draft.directory.trim().startsWith("/")) return "Enter the folder's full path on the server, such as /srv/backups.";
  if (draft.toBucket && (!draft.bucket.trim() || !draft.accessKeyId.trim() || !draft.secret)) return "Enter the bucket, the access key ID and its secret.";
  if (!draft.passphrase) return "Enter a passphrase.";
  if (typeof draft.passphrase === "object" && "text" in draft.passphrase && draft.passphrase.text.length < MIN_PASSPHRASE_LENGTH) {
    return `The passphrase needs at least ${MIN_PASSPHRASE_LENGTH} characters.`;
  }
  return null;
}

export function backupsChanges(draft: BackupsDraft): Changes {
  if (!draft.enabled || !draft.passphrase) return { backups: null };
  return {
    backups: compact<BackupTarget>({
      passphrase_file: draft.passphrase,
      directory: draft.toDirectory ? text(draft.directory) : null,
      s3: draft.toBucket && draft.secret ? compact<S3>({
        bucket: draft.bucket.trim(),
        region: text(draft.region),
        endpoint: text(draft.endpoint),
        prefix: text(draft.prefix),
        access_key_id: draft.accessKeyId.trim(),
        secret_access_key_file: draft.secret,
      }) : null,
    }),
  };
}

// ── The audit log's outputs ──

export type OutputDraft = {
  name: string;
  kind: "syslog" | "file";
  file: string;
  protocol: "udp" | "tcp" | "tls" | "unix";
  // The collector's host and port, or the socket's path.
  target: string;
  framing: "octet_counting" | "newline";
  ca: FileValue | null;
  certificate: FileValue | null;
  key: FileValue | null;
};

export const NEW_OUTPUT: OutputDraft = { name: "", kind: "syslog", file: "", protocol: "tls", target: "", framing: "octet_counting", ca: null, certificate: null, key: null };

const OUTPUT_PREFIX = "audit_export.";

export function auditOutputs(settings: Settings): { name: string; setting: SettingName; output: AuditOutput }[] {
  return Object.entries(settings)
    .filter(([name]) => name.startsWith(OUTPUT_PREFIX))
    .map(([name, output]) => ({ name: name.slice(OUTPUT_PREFIX.length), setting: name as SettingName, output: output as AuditOutput }));
}

export function outputProblem(draft: OutputDraft, names: readonly string[]) {
  const name = draft.name.trim();
  if (!/^[a-z0-9_-]{1,64}$/u.test(name)) return "Give the output a name of lowercase letters, digits, - and _.";
  if (names.includes(name)) return "Another output has that name.";
  if (draft.kind === "file") return draft.file.trim().startsWith("/") ? null : "Enter the file's full path on the server, such as /var/log/meshrmm/audit.jsonl.";
  if (!draft.target.trim()) return draft.protocol === "unix" ? "Enter the socket's path, such as /dev/log." : "Enter the collector's address.";
  if (draft.protocol === "tls" && Boolean(draft.certificate) !== Boolean(draft.key)) return "A client certificate needs its private key, and the other way round.";
  return null;
}

export function outputChanges(draft: OutputDraft): Changes {
  const tls = draft.kind === "syslog" && draft.protocol === "tls";
  const stream = tls || (draft.kind === "syslog" && draft.protocol === "tcp");
  return {
    [`${OUTPUT_PREFIX}${draft.name.trim()}`]: compact<AuditOutput>({
      file: draft.kind === "file" ? draft.file.trim() : null,
      syslog: draft.kind === "syslog" ? `${draft.protocol}://${draft.target.trim()}` : null,
      framing: stream && draft.framing === "newline" ? "newline" : null,
      ca_file: tls ? draft.ca : null,
      certificate: tls ? draft.certificate : null,
      private_key: tls ? draft.key : null,
    }),
  };
}

// ── Code signing ──

export type WindowsDraft = {
  method: "none" | "certificate" | "trusted_signing";
  certificate: FileValue | null;
  password: FileValue | null;
  key: FileValue | null;
  endpoint: string;
  account: string;
  profile: string;
  tenantId: string;
  clientId: string;
  clientSecret: FileValue | null;
  authority: string;
  timestampUrl: string;
  timestampRoots: FileValue | null;
};

export function windowsDraft({ settings }: Pick<ServerPage, "settings">): WindowsDraft {
  const saved = settings["downloads.windows_signing"];
  const trusted = saved?.trusted_signing;
  return {
    method: trusted ? "trusted_signing" : saved ? "certificate" : "none",
    certificate: saved?.certificate ?? null,
    password: saved?.certificate_password_file ?? null,
    key: saved?.private_key ?? null,
    endpoint: trusted?.endpoint ?? "",
    account: trusted?.account ?? "",
    profile: trusted?.certificate_profile ?? "",
    tenantId: trusted?.tenant_id ?? "",
    clientId: trusted?.client_id ?? "",
    clientSecret: trusted?.client_secret_file ?? null,
    authority: trusted?.authority ?? "",
    timestampUrl: saved?.timestamp_url ?? "",
    timestampRoots: saved?.timestamp_roots ?? null,
  };
}

export function windowsProblem(draft: WindowsDraft) {
  if (draft.method === "certificate" && !draft.certificate) return "Choose the code signing certificate.";
  if (draft.method === "trusted_signing" && (
    [draft.endpoint, draft.account, draft.profile, draft.tenantId, draft.clientId].some((field) => !field.trim()) || !draft.clientSecret
  )) return "Fill in the Trusted Signing account and the application that signs with it.";
  return null;
}

export function windowsChanges(draft: WindowsDraft): Changes {
  if (draft.method === "none") return { "downloads.windows_signing": null };
  const dated = { timestamp_url: text(draft.timestampUrl), timestamp_roots: draft.timestampRoots };
  return {
    "downloads.windows_signing": draft.method === "certificate" || !draft.clientSecret
      ? compact<WindowsSigning>({ certificate: draft.certificate, certificate_password_file: draft.password, private_key: draft.key, ...dated })
      : compact<WindowsSigning>({
        trusted_signing: compact<TrustedSigning>({
          endpoint: draft.endpoint.trim(),
          account: draft.account.trim(),
          certificate_profile: draft.profile.trim(),
          tenant_id: draft.tenantId.trim(),
          client_id: draft.clientId.trim(),
          client_secret_file: draft.clientSecret,
          authority: text(draft.authority),
        }),
        ...dated,
      }),
  };
}

export type MacosDraft = { enabled: boolean; certificate: FileValue | null; password: FileValue | null; notaryKey: FileValue | null };

export function macosDraft({ settings }: Pick<ServerPage, "settings">): MacosDraft {
  const saved = settings["downloads.macos_signing"];
  return {
    enabled: Boolean(saved),
    certificate: saved?.certificate ?? null,
    password: saved?.certificate_password_file ?? null,
    notaryKey: saved?.notary_api_key ?? null,
  };
}

export const macosProblem = (draft: MacosDraft) =>
  draft.enabled && (!draft.certificate || !draft.password) ? "Choose the Developer ID certificate and enter its password." : null;

export function macosChanges(draft: MacosDraft): Changes {
  if (!draft.enabled || !draft.certificate || !draft.password) return { "downloads.macos_signing": null };
  return {
    "downloads.macos_signing": compact<MacosSigning>({
      certificate: draft.certificate,
      certificate_password_file: draft.password,
      notary_api_key: draft.notaryKey,
    }),
  };
}

// ── Limits and logs ──

const MEGABYTE = 1024 * 1024;

export type LimitsDraft = { fileMegabytes: string; connections: string; acquireSeconds: string; writeSeconds: string; logLevel: string; logFormat: "text" | "json" };

export function limitsDraft({ settings }: Pick<ServerPage, "settings">): LimitsDraft {
  return {
    fileMegabytes: shown(settings["toolbox.max_file_bytes"], MEGABYTE),
    connections: shown(settings["database.max_connections"]),
    acquireSeconds: shown(settings["database.acquire_timeout_seconds"]),
    writeSeconds: shown(settings["database.write_timeout_seconds"]),
    logLevel: settings["log.level"] ?? "",
    logFormat: settings["log.format"] ?? "text",
  };
}

export function limitsChanges(draft: LimitsDraft): Changes {
  return {
    "toolbox.max_file_bytes": number(draft.fileMegabytes, MEGABYTE),
    "database.max_connections": number(draft.connections),
    "database.acquire_timeout_seconds": number(draft.acquireSeconds),
    "database.write_timeout_seconds": number(draft.writeSeconds),
    "log.level": text(draft.logLevel),
    "log.format": draft.logFormat === "json" ? "json" : null,
  };
}

// A default in the unit its field shows.
export function defaultText(page: ServerPage, name: SettingName, factor = 1) {
  const value = page.defaults[name];
  return typeof value === "string" || typeof value === "number" ? shown(value, factor) : "";
}
export const defaultMegabytes = (page: ServerPage) => defaultText(page, "toolbox.max_file_bytes", MEGABYTE);
