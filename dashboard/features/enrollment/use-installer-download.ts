import { type FormEvent, useEffect, useRef, useState } from "react";
import { type AuthorizedFetch, expectJson, jsonBody } from "../../lib/http";
import {
  type AgentPlatform,
  fetchInstallerBuild,
  isWindowsPlatform,
  linuxInstallCommand,
  macInstallCommand,
  saveEnrolledInstaller,
} from "./installer";
import { type IssuedInstaller, initialPlatform, unpackInstaller } from "./progress";

type Pending = { deviceId: string; expiresAt: number; command: string | null };

// Mounted with the dialog, so closing it forgets its one-time command.
export function useInstallerDownload(authorizedFetch: AuthorizedFetch, initialCompany: string) {
  const [platform, setPlatform] = useState(() => initialPlatform(navigator));
  const [companyId, setCompanyId] = useState(initialCompany);
  const [isDownloading, setIsDownloading] = useState(false);
  const [pending, setPending] = useState<Pending | null>(null);
  const [error, setError] = useState<string | null>(null);

  // Discard an unfinished download on close or after a change of company
  // or platform. Saving it would enroll the device under the wrong choice.
  const choice = useRef(0);
  useEffect(() => () => { choice.current += 1; }, []);
  const clear = () => {
    choice.current += 1;
    setIsDownloading(false);
    setPending(null);
    setError(null);
  };

  const download = async (event: FormEvent) => {
    event.preventDefault();
    const chosen = ++choice.current;
    const current = () => choice.current === chosen;
    setIsDownloading(true);
    setError(null);
    try {
      // Don't spend an authorization until the Windows build is verified.
      const windows = isWindowsPlatform(platform) ? { platform, build: await fetchInstallerBuild(platform) } : null;
      if (!current()) return;
      const requestedAt = Date.now();
      const response = await authorizedFetch("/v1/agent-installers", jsonBody({ platform, company_id: companyId || null }));
      const issued = await expectJson<IssuedInstaller>(response, "The Agent installer could not be authorized.");
      if (!current()) return;
      const { bootstrap, deviceId, expiresAt } = unpackInstaller(issued, requestedAt);
      if (windows) {
        saveEnrolledInstaller(windows.platform, windows.build, bootstrap);
        setPending({ deviceId, expiresAt, command: null });
      } else {
        const install = platform === "macos" ? macInstallCommand : linuxInstallCommand;
        setPending({ deviceId, expiresAt, command: install(bootstrap.server, bootstrap) });
      }
    } catch (downloadError) {
      if (current()) setError(downloadError instanceof Error ? downloadError.message : "The Agent installer could not be created.");
    } finally {
      if (current()) setIsDownloading(false);
    }
  };

  return {
    platform, companyId, isDownloading, pending, error, clear, download,
    changePlatform: (next: AgentPlatform) => { clear(); setPlatform(next); },
    changeCompany: (next: string) => { clear(); setCompanyId(next); },
  };
}
