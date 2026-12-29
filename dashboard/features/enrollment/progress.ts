import { detectViewerPlatform, type NavigatorLike } from "../session/viewer-downloads.ts";
import type { AgentInstallerBootstrap, AgentPlatform } from "./installer.ts";

// The computer being enrolled can be different from this one. Start with
// our platform when the browser identifies it and always let the user choose.
export function initialPlatform(nav: NavigatorLike): AgentPlatform {
  switch (detectViewerPlatform(nav)) {
    case "macos-arm64": return "macos";
    case "linux-x64":
    case "linux-arm64": return "linux";
    case "windows-x64": return /arm64|aarch64/i.test(nav.userAgent ?? "") ? "windows-arm64" : "windows-x64";
    default: return "windows-x64";
  }
}

export type IssuedInstaller = AgentInstallerBootstrap & { device_id: string; issued_at_unix_ms: number };

// The dashboard watches the device ID in its existing event stream. Neither
// that ID nor our local deadline belongs in the installer sent to the Agent.
export function unpackInstaller(issued: IssuedInstaller, requestedAt: number) {
  const { server, install_token, expires_at_unix_ms, device_id, issued_at_unix_ms } = issued;
  return {
    bootstrap: { server, install_token, expires_at_unix_ms },
    deviceId: device_id,
    // Measure from just before the request so network time counts against
    // the clock even if the browser and server disagree about the time.
    expiresAt: requestedAt + (expires_at_unix_ms - issued_at_unix_ms),
  };
}

export function remainingTime(expiresAt: number, now: number): string | null {
  const seconds = Math.ceil((expiresAt - now) / 1000);
  return seconds > 0 ? `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}` : null;
}
