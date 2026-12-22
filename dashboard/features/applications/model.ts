// Third-party applications as the server sends them: the library, each
// device's packages, the fleet's outdated ones, and installs, updates and
// uninstalls. How the website words, checks and filters them. See
// docs/application-deployment.md. Imports carry the .ts extension so
// node:test can load this module directly.
import type { DevicePlatform } from "../agents/types.ts";

export type PackageSource = "winget" | "chocolatey" | "homebrew" | "homebrew_cask" | "flatpak" | "snap" | "custom";
export type ManagerSource = Exclude<PackageSource, "custom">;

export const SOURCES: readonly PackageSource[] = ["winget", "chocolatey", "homebrew", "homebrew_cask", "flatpak", "snap", "custom"];

export const SOURCE_LABELS: Record<PackageSource, string> = {
  winget: "winget",
  chocolatey: "Chocolatey",
  homebrew: "Homebrew",
  homebrew_cask: "Homebrew cask",
  flatpak: "Flatpak",
  snap: "Snap",
  custom: "Custom installer",
};

// The platform each package manager runs on.
export const SOURCE_PLATFORM: Record<ManagerSource, DevicePlatform> = {
  winget: "windows",
  chocolatey: "windows",
  homebrew: "macos",
  homebrew_cask: "macos",
  flatpak: "linux",
  snap: "linux",
};

// What a package ID looks like, for the editor's placeholder.
export const SOURCE_EXAMPLES: Record<ManagerSource, string> = {
  winget: "Mozilla.Firefox",
  chocolatey: "firefox",
  homebrew: "wget",
  homebrew_cask: "firefox",
  flatpak: "org.mozilla.firefox",
  snap: "firefox",
};

// The installer files each platform runs.
export const INSTALLER_KINDS: Record<DevicePlatform, string> = {
  windows: ".msi, .exe, .ps1, .cmd or .bat",
  macos: ".pkg or .sh",
  linux: ".deb, .rpm, .sh, .run or .bin",
};

export type DetectionRule =
  | { kind: "application"; name: string; min_version?: string }
  | { kind: "file"; path: string }
  | { kind: "registry"; key: string; value?: string };

// One way to install a library application.
export type Source = {
  source: PackageSource;
  platform: DevicePlatform;
  // Empty for a custom installer.
  package_id: string;
  file_id?: string;
  // The installer file, while it is in the toolbox.
  file_name?: string;
  file_size_bytes?: number;
  file_sha256?: string;
  install_arguments?: string;
  uninstall_command?: string;
  detection?: DetectionRule;
};

// GET /v1/applications
export type Application = {
  id: string;
  name: string;
  description: string;
  pinned_version: string | null;
  sources: Source[];
  created_at: number;
  updated_at: number;
  // How many devices have it, and have it outdated.
  installed: number;
  outdated: number;
  // The policies that install or update it, by name.
  policies: string[];
};

export type ManagerState = { source: PackageSource; version?: string; error?: string };

// A device's package managers at its last scan.
export type ScanStatus = { managers: ManagerState[]; scanned_at: number; received_at: number };

// A package installed on a device.
export type DevicePackage = {
  source: PackageSource;
  package_id: string;
  name: string;
  version: string | null;
  available_version: string | null;
  // When the server first saw it outdated.
  outdated_since: number | null;
  // The library application it is, if any.
  application_id: string | null;
  application_name: string | null;
  // Pinned in the library: updates leave it alone.
  held: boolean;
};

export type RunAction = "scan" | "install" | "update" | "uninstall";
// A run is skipped when nothing in it was for the device.
export type RunStatus = "pending" | "succeeded" | "partial" | "failed" | "skipped" | "lost";
// An item is skipped when it isn't for the device: no source it can use, or
// pinned in the library.
export type ItemOutcome = "succeeded" | "unchanged" | "skipped" | "failed";
export type UpdateMode = "all" | "only" | "except";

export type RunItem = {
  position: number;
  name: string;
  source: PackageSource | null;
  package_id: string | null;
  outcome: ItemOutcome;
  version: string | null;
  exit_code: number | null;
  error: string | null;
  // A single run's only; lists leave it out.
  output?: string;
  reboot_required: boolean;
};

// A scan, install, update or uninstall the server asked a device for.
export type ApplicationRun = {
  id: string;
  device_id: string;
  device_name: string | null;
  action: RunAction;
  // Such as "Install Firefox and 7-Zip".
  summary: string;
  status: RunStatus;
  progress: string | null;
  requested_by: string;
  // The device's user who ran it from the tray, for a self-service item.
  device_user: string | null;
  policy_name: string | null;
  job_id: string | null;
  error: string | null;
  succeeded: number;
  // Already as asked: up to date, installed, or not installed.
  unchanged: number;
  skipped: number;
  failed: number;
  reboot_required: boolean;
  created_at: number;
  completed_at: number | null;
  items?: RunItem[];
};

// GET /v1/agents/{id}/packages
export type DevicePackages = {
  device_id: string;
  // Null before the device's first scan.
  status: ScanStatus | null;
  scanning: ApplicationRun | null;
  running: ApplicationRun | null;
  packages: DevicePackage[];
};

// GET /v1/packages/outdated: a package outdated on some devices.
export type OutdatedPackage = {
  source: PackageSource;
  package_id: string;
  name: string;
  application_id: string | null;
  application_name: string | null;
  held: boolean;
  // The newest version a scan offered.
  available_version: string | null;
  // How many devices have it outdated.
  devices: number;
};

// Of the packages that aren't pinned: how many are outdated anywhere, and
// how many updates (a device and a package it has outdated) they make.
export type OutdatedTotals = { packages: number; updates: number };

// A page of the fleet's outdated packages, on the most devices first.
export type OutdatedPage = { packages: OutdatedPackage[]; matching: number; totals: OutdatedTotals };

// GET /v1/packages/outdated/devices: a device with a package outdated.
export type OutdatedDevice = {
  device_id: string;
  device_name: string;
  version: string | null;
  available_version: string | null;
  outdated_since: number | null;
};

// A page of a package's devices, in device ID order; `next` asks for the
// page after it, and is null on the last.
export type OutdatedDevicesPage = { devices: OutdatedDevice[]; next: string | null };

// How many outdated packages, or devices of one, a page asks for.
export const OUTDATED_PAGE_SIZE = 100;
// The longest search the server takes.
export const MAX_OUTDATED_QUERY_LENGTH = 200;

// A program from the device's software inventory, to uninstall, as the
// inventory lists it: the source says how the device removes it.
export type InventoryProgram = { name: string; source: string; version?: string; architecture?: string; user?: string };

// POST /v1/agents/{id}/application-runs, and a job's `applications`.
export type RunRequest = {
  action: Exclude<RunAction, "scan">;
  application_ids?: string[];
  packages?: string[];
  mode?: UpdateMode;
  inventory?: InventoryProgram[];
};

export const ACTION_LABELS: Record<RunAction, string> = {
  scan: "Scan",
  install: "Install",
  update: "Update",
  uninstall: "Uninstall",
};

export const RUN_STATUS_LABELS: Record<RunStatus, string> = {
  pending: "Running",
  succeeded: "Succeeded",
  partial: "Partly failed",
  failed: "Failed",
  skipped: "Skipped",
  lost: "No result",
};

export const OUTCOME_LABELS: Record<ItemOutcome, string> = {
  succeeded: "Done",
  unchanged: "Nothing to do",
  skipped: "Skipped",
  failed: "Failed",
};

export const MODE_LABELS: Record<UpdateMode, string> = {
  all: "Every outdated application",
  only: "Only the chosen applications",
  except: "Every outdated application except the chosen ones",
};

export const runTone = (status: RunStatus) =>
  status === "succeeded" ? "success" : status === "pending" ? "pending" : status === "skipped" ? "muted" : "problem";

export const itemTone = (outcome: ItemOutcome) =>
  outcome === "failed" ? "problem" : outcome === "skipped" ? "muted" : "success";

const ALREADY: Record<RunAction, string> = {
  scan: "up to date",
  install: "installed",
  update: "up to date",
  uninstall: "not installed",
};

const applicationsCount = (count: number) => count === 1 ? "1 application" : `${count} applications`;

// A finished run's counts, as its History row shows them: "2 done, 1 failed",
// or "Nothing to do: 2 applications already up to date".
export function runCounts(run: Pick<ApplicationRun, "action" | "status" | "succeeded" | "unchanged" | "skipped" | "failed">) {
  const already = ALREADY[run.action];
  if (!run.succeeded && !run.skipped && !run.failed) {
    if (run.unchanged) return `Nothing to do: ${applicationsCount(run.unchanged)} already ${already}`;
    return run.status === "succeeded" && run.action === "update" ? "Nothing to do: nothing was outdated" : "";
  }
  return [
    run.succeeded ? `${run.succeeded} done` : null,
    run.unchanged ? `${run.unchanged} already ${already}` : null,
    run.skipped ? `${run.skipped} skipped` : null,
    run.failed ? `${run.failed} failed` : null,
  ].filter(Boolean).join(", ");
}

export const MAX_RUN_ITEMS = 50;
export const MAX_NAME_CHARS = 120;
export const MAX_DESCRIPTION_BYTES = 1000;
export const MAX_SOURCES = 12;
export const MAX_COMMAND_CHARS = 2000;
const MAX_PACKAGE_ID_CHARS = 200;
const MAX_VERSION_CHARS = 64;

// A package as the API names it: `source:id`.
export const packageKey = (pkg: { source: PackageSource; package_id: string }) => `${pkg.source}:${pkg.package_id}`;

const ID_EXTRA: Record<ManagerSource, string> = {
  winget: "._-+",
  chocolatey: "._-",
  homebrew: "._-+@/",
  homebrew_cask: "._-+@/",
  flatpak: "._-",
  snap: "-",
};

// Whether `id` could be a package ID of the manager, as the server checks:
// letters, digits and the manager's punctuation, starting with a letter or
// digit, so it can never be read as an option.
export function validPackageId(source: ManagerSource, id: string) {
  if (!id || Array.from(id).length > MAX_PACKAGE_ID_CHARS || id.includes("..")) return false;
  if (!/^[A-Za-z0-9]/u.test(id)) return false;
  if (source === "snap" && /[A-Z]/u.test(id)) return false;
  const extra = ID_EXTRA[source];
  return Array.from(id).every((char) => /^[A-Za-z0-9]$/u.test(char) || extra.includes(char));
}

export const validVersion = (version: string) =>
  version.length > 0 && version.length <= MAX_VERSION_CHARS && /^[A-Za-z0-9][A-Za-z0-9.\-_+~:]*$/u.test(version);

// eslint-disable-next-line no-control-regex
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/u;
const REGISTRY_ROOTS = ["HKLM", "HKEY_LOCAL_MACHINE", "HKCU", "HKEY_CURRENT_USER", "HKU", "HKEY_USERS", "HKCR", "HKEY_CLASSES_ROOT"];

// The platforms a library application installs on.
export const platformsOf = (application: Pick<Application, "sources">): DevicePlatform[] =>
  (["windows", "macos", "linux"] as const).filter((platform) => application.sources.some((source) => source.platform === platform));

// "winget Mozilla.Firefox", or the installer's file name.
export function describeSource(source: Source) {
  if (source.source === "custom") return `${source.file_name ?? "Deleted file"}`;
  return `${SOURCE_LABELS[source.source]} ${source.package_id}`;
}

// The library applications that install on `platform`.
export const applicationsFor = (applications: readonly Application[], platform: DevicePlatform) =>
  applications.filter((application) => application.sources.some((source) => source.platform === platform));

// "Firefox", "Firefox and 7-Zip", or "3 applications", as the server words
// summaries.
export function namesText(names: readonly string[]) {
  if (names.length === 0) return "nothing";
  if (names.length === 1) return names[0];
  if (names.length === 2) return `${names[0]} and ${names[1]}`;
  return `${names.length} applications`;
}

// What an update covers, in words.
export function describeUpdate(mode: UpdateMode, names: readonly string[]) {
  if (mode === "all") return "Update all applications";
  if (mode === "only") return `Update ${namesText(names)}`;
  return `Update all applications except ${namesText(names)}`;
}

// "Firefox 128.0 → 129.0", for an outdated package.
export function versionChange(pkg: Pick<DevicePackage, "version" | "available_version">) {
  if (!pkg.available_version) return pkg.version ?? "";
  return `${pkg.version ?? "?"} → ${pkg.available_version}`;
}

// The device's packages that a search matches, by name, ID or library
// application, outdated first as the server sends them.
export function filterPackages(packages: readonly DevicePackage[], query: string, outdatedOnly: boolean) {
  const needle = query.trim().toLocaleLowerCase();
  return packages.filter((pkg) =>
    (!outdatedOnly || pkg.available_version !== null)
    && (!needle || [pkg.name, pkg.package_id, pkg.application_name ?? ""].some((text) => text.toLocaleLowerCase().includes(needle))));
}

// The query of a page of the fleet's outdated packages: those a search
// matches (by name, ID or library application), from `offset`.
export function outdatedQuery(query: string, offset: number, limit = OUTDATED_PAGE_SIZE) {
  const params = new URLSearchParams();
  const text = query.trim();
  if (text) params.set("query", text);
  params.set("limit", String(limit));
  if (offset) params.set("offset", String(offset));
  return params.toString();
}

// The query of a page of the devices with `pkg` outdated, after the device
// `after` (the page before's `next`).
export function outdatedDevicesQuery(pkg: Pick<OutdatedPackage, "source" | "package_id">, after: string | null, limit = OUTDATED_PAGE_SIZE) {
  const params = new URLSearchParams({ package: packageKey(pkg), limit: String(limit) });
  if (after) params.set("after", after);
  return params.toString();
}

// The devices of a package shown so far, with the page after `after`
// joined. Only the page asked after the last one shown joins; a device
// that moved between pages stays where it was first shown.
export function joinDevicePage(list: OutdatedDevicesPage, after: string, page: OutdatedDevicesPage): OutdatedDevicesPage {
  if (list.next !== after) return list;
  const shown = new Set(list.devices.map((device) => device.device_id));
  return { devices: [...list.devices, ...page.devices.filter((device) => !shown.has(device.device_id))], next: page.next };
}

// Where an update of outdated applications runs, in words, after "the
// devices where": "Firefox is outdated", "any of Firefox and 7-Zip is
// outdated", or with none chosen any that isn't pinned.
export function outdatedLabel(names: readonly string[]) {
  if (!names.length) return "an application that isn't pinned is outdated";
  return names.length === 1 ? `${names[0]} is outdated` : `any of ${namesText(names)} is outdated`;
}

// The outdated list's footer: "3 applications, on the most devices first".
export function outdatedSummary(matching: number, searching: boolean) {
  const count = `${matching} ${matching === 1 ? "application" : "applications"}`;
  return searching ? `${count} ${matching === 1 ? "matches" : "match"}` : `${count}, on the most devices first`;
}

// How many updates the chosen packages make: each device counts once per
// package it has outdated, so devices with several are counted again.
export const chosenUpdates = (packages: readonly Pick<OutdatedPackage, "devices">[]) =>
  packages.reduce((sum, pkg) => sum + pkg.devices, 0);

// Programs from the inventory that MeshRMM can uninstall: all but Windows
// programs installed for one user, which need their user signed in.
export const uninstallableInventory = <T extends { source: string }>(programs: readonly T[]) =>
  programs.filter((program) => program.source !== "windows_user");

// An inventory entry as a run asks to uninstall it, with the account a
// per-user Flatpak is installed for.
export const inventoryProgram = (program: { name: string; source: string; version: string | null; architecture: string | null; user?: string | null }): InventoryProgram => ({
  name: program.name,
  source: program.source,
  ...(program.version && { version: program.version }),
  ...(program.architecture && { architecture: program.architecture }),
  ...(program.user && { user: program.user }),
});

export const sameProgram = (left: InventoryProgram, right: InventoryProgram) =>
  left.name === right.name && left.source === right.source && (left.version ?? null) === (right.version ?? null) && (left.architecture ?? null) === (right.architecture ?? null) && (left.user ?? null) === (right.user ?? null);

// What uninstalling a program from the software list does on each platform.
export const INVENTORY_UNINSTALL_HELP: Record<DevicePlatform, string> = {
  windows: "Programs installed for every user, and Microsoft Store apps, as Windows lists them. The device runs each program’s quiet uninstaller, or removes it with Windows Installer; a program with neither can’t be uninstalled this way, so use a script, or add it to the library with an uninstall command. A Store app is removed for every user who has it and no longer installed for new users; apps Windows marks as part of itself, and App Installer, are refused.",
  macos: "Applications in the Applications folders. The device uninstalls each with Homebrew if a cask installed it, removes it with its installer package’s files if a package did, and otherwise removes the application. Apple’s applications and MeshRMM’s Agent are refused.",
  linux: "Packages, Flatpaks and snaps, as the device lists them. The device removes each with the package manager that installed it; a Flatpak in a user’s own installation is removed as that user, keeping their data. What the system needs is refused: essential and protected packages, the running kernel, MeshRMM’s Agent, and packages whose removal would take others with them.",
};

// ---- The library editor ----

export type DetectionKind = DetectionRule["kind"];

export type SourceDraft = {
  source: PackageSource;
  // A custom installer's platform; package managers have their own.
  platform: DevicePlatform;
  packageId: string;
  fileId: string;
  installArguments: string;
  uninstallCommand: string;
  detection: DetectionKind;
  detectionName: string;
  detectionMinVersion: string;
  detectionPath: string;
  detectionKey: string;
  detectionValue: string;
};

export type ApplicationDraft = {
  name: string;
  description: string;
  pinnedVersion: string;
  sources: SourceDraft[];
};

export function sourceDraft(source: Partial<Source> & Pick<Source, "source">): SourceDraft {
  const detection = source.detection;
  const platform = source.source === "custom" ? source.platform ?? "windows" : SOURCE_PLATFORM[source.source];
  return {
    source: source.source,
    platform,
    packageId: source.package_id ?? "",
    fileId: source.file_id ?? "",
    installArguments: source.install_arguments ?? "",
    uninstallCommand: source.uninstall_command ?? "",
    detection: detection?.kind ?? "application",
    detectionName: detection?.kind === "application" ? detection.name : "",
    detectionMinVersion: detection?.kind === "application" ? detection.min_version ?? "" : "",
    detectionPath: detection?.kind === "file" ? detection.path : "",
    detectionKey: detection?.kind === "registry" ? detection.key : "",
    detectionValue: detection?.kind === "registry" ? detection.value ?? "" : "",
  };
}

export function applicationDraft(application: Application | null): ApplicationDraft {
  return {
    name: application?.name ?? "",
    description: application?.description ?? "",
    pinnedVersion: application?.pinned_version ?? "",
    sources: application ? application.sources.map(sourceDraft) : [sourceDraft({ source: "winget" })],
  };
}

const oneLine = (text: string) => Array.from(text).length <= MAX_COMMAND_CHARS && !CONTROL.test(text);

function sourceProblem(draft: SourceDraft): string | null {
  if (draft.source !== "custom") {
    const id = draft.packageId.trim();
    if (!id) return `Enter the ${SOURCE_LABELS[draft.source]} package ID.`;
    if (!validPackageId(draft.source, id)) return `“${id}” isn’t a ${SOURCE_LABELS[draft.source]} package ID.`;
    return null;
  }
  if (!draft.fileId) return "Choose the installer file from the toolbox.";
  if (!oneLine(draft.installArguments.trim())) return `Installer arguments must be at most ${MAX_COMMAND_CHARS} characters on one line.`;
  if (!oneLine(draft.uninstallCommand.trim())) return `The uninstall command must be at most ${MAX_COMMAND_CHARS} characters on one line.`;
  switch (draft.detection) {
    case "application": {
      const name = draft.detectionName.trim();
      if (!name || !oneLine(name)) return "Enter the name the installed application has in the device’s software list.";
      const version = draft.detectionMinVersion.trim();
      if (version && !validVersion(version)) return "The minimum version may use letters, digits and . - _ + ~ : only.";
      return null;
    }
    case "file": {
      const path = draft.detectionPath.trim();
      return path && oneLine(path) ? null : "Enter the path of a file or folder the installer creates.";
    }
    case "registry": {
      if (draft.platform !== "windows") return "Registry detection is for Windows installers.";
      const key = draft.detectionKey.trim();
      const root = key.split("\\")[0].toUpperCase();
      if (!key || !oneLine(key) || !REGISTRY_ROOTS.includes(root)) return "Enter a registry key starting with HKLM, HKCU, HKU or HKCR.";
      return oneLine(draft.detectionValue.trim()) ? null : "The registry value name isn’t valid.";
    }
  }
}

// Why the draft can't be saved, or null when it can.
export function applicationDraftProblem(draft: ApplicationDraft): string | null {
  const name = draft.name.trim();
  if (!name || Array.from(name).length > MAX_NAME_CHARS || CONTROL.test(name)) return `Give the application a name of up to ${MAX_NAME_CHARS} characters.`;
  if (new TextEncoder().encode(draft.description.trim()).length > MAX_DESCRIPTION_BYTES) return `The description must be at most ${MAX_DESCRIPTION_BYTES} bytes.`;
  const version = draft.pinnedVersion.trim();
  if (version && !validVersion(version)) return "The pinned version may use letters, digits and . - _ + ~ : only.";
  if (!draft.sources.length) return "Add at least one way to install the application.";
  if (draft.sources.length > MAX_SOURCES) return `An application has at most ${MAX_SOURCES} ways to install.`;
  for (const source of draft.sources) {
    const problem = sourceProblem(source);
    if (problem) return problem;
  }
  const seen = new Set<string>();
  for (const source of draft.sources) {
    const key = source.source === "custom" ? `custom:${source.platform}:${source.fileId}` : `${source.source}:${source.packageId.trim().toLowerCase()}`;
    if (seen.has(key)) return "The application lists the same source twice.";
    seen.add(key);
  }
  return null;
}

const blank = (text: string) => text.trim() || undefined;

function sourceInput(draft: SourceDraft) {
  if (draft.source !== "custom") return { source: draft.source, package_id: draft.packageId.trim() };
  const detection: DetectionRule = draft.detection === "application"
    ? { kind: "application", name: draft.detectionName.trim(), ...(blank(draft.detectionMinVersion) && { min_version: draft.detectionMinVersion.trim() }) }
    : draft.detection === "file"
      ? { kind: "file", path: draft.detectionPath.trim() }
      : { kind: "registry", key: draft.detectionKey.trim(), ...(blank(draft.detectionValue) && { value: draft.detectionValue.trim() }) };
  return {
    source: "custom",
    platform: draft.platform,
    file_id: draft.fileId,
    install_arguments: blank(draft.installArguments) ?? null,
    uninstall_command: blank(draft.uninstallCommand) ?? null,
    detection,
  };
}

const installers = (sources: readonly SourceDraft[]) =>
  sources.filter((source) => source.source === "custom").map((source) => JSON.stringify(sourceInput(source)));

// Whether saving the draft over `application` (null for a new one) adds or
// changes a custom installer, as the server sees it: that needs scripts.run
// as well as applications.manage, since custom installers run as SYSTEM or
// root. Removing or reordering ways to install doesn't.
export function installersChanged(application: Application | null, draft: ApplicationDraft): boolean {
  const before = new Set(installers(application?.sources.map(sourceDraft) ?? []));
  return installers(draft.sources).some((installer) => !before.has(installer));
}

export const INSTALLERS_NEED_SCRIPTS = "Adding or changing a custom installer needs the scripts.run permission too, because it runs as SYSTEM or root.";

// The request body that saves the draft. Call only when it has no problem.
export function applicationInput(draft: ApplicationDraft) {
  return {
    name: draft.name.trim(),
    description: draft.description.trim(),
    pinned_version: blank(draft.pinnedVersion) ?? null,
    sources: draft.sources.map(sourceInput),
  };
}
