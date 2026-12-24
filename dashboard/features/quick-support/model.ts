// Quick Support, help with a computer that isn't enrolled: the sessions as
// the server lists them, and the program the public page hands out. Imports
// carry the .ts extension so node:test can load this module directly.
import { type NavigatorLike, detectViewerPlatform } from "../session/viewer-downloads.ts";
import type { QuickSupportPayload } from "../enrollment/installer.ts";

// GET /v1/quick-support
export type SupportSession = {
  id: string;
  technician: string;
  // Whether the user gave the code, so may connect.
  mine: boolean;
  company: { id: string; name: string } | null;
  created_at: number;
  // When the code expires or, once used, when the session ends at the latest.
  expires_at: number;
  computer: SupportComputer | null;
};

// The computer that used the code. Its `reported_` details are what it said
// of itself, which anyone could have made up.
export type SupportComputer = {
  joined_at: number;
  online: boolean;
  // The server picks it, and the person sees it too.
  check_number: string;
  ip: string;
  platform: string;
  reported_name: string;
  reported_user: string;
  reported_system: string;
  elevated: boolean;
  in_session: boolean;
  enrollment: "offered" | "accepted" | "declined" | null;
};

// POST /v1/quick-support; the code is shown only here.
export type CreatedSupport = { id: string; code: string; link: string; expires_at: number };

export const CODE_DIGITS = 9;

// "123 456 789", as the program shows a code.
export const groupedCode = (code: string) => code.replace(/(\d{3})(?=\d)/g, "$1 ");

// The digits of what someone typed or pasted, or null when that is no code.
export function parseCode(text: string): string | null {
  const digits = text.replace(/[\s.-]/g, "");
  return new RegExp(`^[0-9]{${CODE_DIGITS}}$`).test(digits) ? digits : null;
}

// What the technician's pages call the computer: the check number, which it
// can't choose, unlike its name.
export const supportName = (session: Pick<SupportSession, "computer">) =>
  session.computer ? `Support computer ${session.computer.check_number}` : "Support computer";

// Where a session stands, for its badge.
export function supportState({ computer }: Pick<SupportSession, "computer">): { label: string; badge: string } {
  if (!computer) return { label: "Waiting for the code", badge: "badge-muted" };
  if (!computer.online) return { label: "Offline", badge: "badge-warn" };
  return computer.in_session ? { label: "In session", badge: "" } : { label: "Ready", badge: "badge-good" };
}

// "14 min", or "less than a minute", until `expiresAt`.
export function timeLeft(expiresAt: number, now: number): string {
  const minutes = Math.round((expiresAt - now) / 60_000);
  if (minutes < 1) return "less than a minute";
  if (minutes < 120) return `${minutes} min`;
  return `${Math.round(minutes / 60)} hours`;
}

export type SupportPlatform = "windows-x64" | "windows-arm64" | "macos" | "linux-x64" | "linux-arm64";

export const SUPPORT_PLATFORMS: Record<SupportPlatform, string> = {
  "windows-x64": "Windows 10/11 (x64)",
  "windows-arm64": "Windows 11 (ARM64)",
  macos: "macOS 12.3 or newer",
  "linux-x64": "Linux (x64)",
  "linux-arm64": "Linux (arm64)",
};

// The Linux builds, which carry the code after the executable, as unsigned
// Windows builds do.
export const LINUX_BUILDS = {
  "linux-x64": { binary: "/downloads/meshrmm-agent-linux-x64", target: "agent-linux-x64" },
  "linux-arm64": { binary: "/downloads/meshrmm-agent-linux-arm64", target: "agent-linux-arm64" },
} as const;

export const isLinux = (platform: SupportPlatform): platform is keyof typeof LINUX_BUILDS => platform in LINUX_BUILDS;

export const WINDOWS_FILE = "MeshRMM-Support.exe";
export const LINUX_FILE = "MeshRMM-Support";

// The computer the public page is open on, or null when it can't run the
// program or doesn't say, as a phone.
export function detectSupportPlatform(nav: NavigatorLike | null | undefined): SupportPlatform | null {
  const platform = detectViewerPlatform(nav);
  return platform === "macos-arm64" ? "macos" : platform;
}

export const supportPayload = (origin: string, code: string): QuickSupportPayload => ({
  quick_support: { server: origin, code },
});

// The command that runs the downloaded Linux program, which a browser saves
// without the right to run.
export const LINUX_RUN_COMMAND = `chmod +x ~/Downloads/${LINUX_FILE} && ~/Downloads/${LINUX_FILE}`;

// The command that downloads, checks, runs and removes the Mac program:
// writing the code into a signed app would break its signature. The code goes
// in front of the script, as every user can read a program's arguments.
export function macSupportCommand(origin: string, code: string): string {
  const script = `curl -fsSL ${origin}/support-macos.sh`;
  return `${code ? `{ echo CODE=${code}; ${script}; }` : script} | /bin/sh -s -- ${origin}`;
}
