// The native viewer builds each server release ships (see
// scripts/release-artifacts.mjs). A server without them, as in local
// development, answers these links with 404s.
export type ViewerPlatform = "windows-x64" | "macos-arm64" | "linux-x64" | "linux-arm64";

// How the viewer is installed: by opening the download on Windows, and with a
// command on the others. Linux browsers save a program without the right to
// run, and macOS blocks a downloaded app that isn't notarized. The command
// picks the build for the computer's CPU itself.
export type ViewerSystem = "windows" | "macos" | "linux";

export const VIEWER_SYSTEMS: Record<ViewerSystem, string> = {
  windows: "Windows 10/11 (x64)",
  // Safari cannot report the CPU, so the name says which Macs run it.
  macos: "macOS (Apple silicon)",
  linux: "Linux (x64 and arm64)",
};

export const viewerSystem = (platform: ViewerPlatform): ViewerSystem => platform.split("-")[0] as ViewerSystem;

export const WINDOWS_VIEWER = "/downloads/meshrmm-remote-windows-x64.exe";

// The command that installs the viewer for the user who runs it.
export function viewerInstallCommand(system: "macos" | "linux", origin: string): string {
  const script = `${origin}/install-viewer.sh`;
  // Ubuntu's desktop comes with wget but not curl, Fedora's with curl.
  const fetched = system === "macos" ? `curl -fsSL ${script}` : `(curl -fsSL ${script} 2>/dev/null || wget -nv -O- ${script})`;
  return `${fetched} | sh -s -- ${origin}`;
}

// Why the server can't serve the viewer build at `href` now, or null when it
// can. While the server signs its Windows builds with its company's
// certificate, or when it couldn't, it answers 503 with a message, and a
// server without the build answers 404; a plain download link would save any
// such answer as the build.
export async function viewerDownloadProblem(href: string, fetcher: typeof fetch = fetch): Promise<string | null> {
  const probe = await fetcher(href, { method: "HEAD", cache: "no-store" });
  if (probe.ok) return null;
  const response = await fetcher(href, { cache: "no-store" });
  if (response.ok) {
    // It can now.
    await response.body?.cancel();
    return null;
  }
  const answer = (await response.json().catch(() => null)) as { error?: unknown } | null;
  if (typeof answer?.error === "string") return answer.error;
  return response.status === 503
    ? "This download isn't available yet. Try again in a few minutes."
    : `This download isn't available: the server answered ${response.status}.`;
}

export type NavigatorLike = {
  userAgent?: string;
  maxTouchPoints?: number;
  userAgentData?: { platform?: string } | null;
};

// The viewer build for this browser's computer, or null when there is none or
// the platform is unclear (the caller then offers every build).
export function detectViewerPlatform(nav: NavigatorLike | null | undefined): ViewerPlatform | null {
  if (!nav) return null;
  const userAgent = nav.userAgent ?? "";
  // Windows on ARM runs the x64 build under emulation.
  if (nav.userAgentData?.platform === "Windows" || /Windows NT/.test(userAgent)) return "windows-x64";
  // iPadOS asks for desktop sites with a Mac user agent; only a touch screen
  // tells them apart.
  if (/Macintosh/.test(userAgent) && (nav.maxTouchPoints ?? 0) <= 1) return "macos-arm64";
  // Android and ChromeOS say Linux too, and run neither build.
  const platform = nav.userAgentData?.platform;
  if (platform === "Android" || platform === "Chrome OS" || /Android|CrOS/.test(userAgent)) return null;
  if (platform === "Linux" || /Linux/.test(userAgent)) {
    // Chrome says x86_64 on every Linux computer, so an ARM one finds its
    // build under the other platforms.
    return /aarch64|arm64/.test(userAgent) ? "linux-arm64" : "linux-x64";
  }
  return null;
}
