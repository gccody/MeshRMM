
import { type FormEvent, useCallback, useRef, useState } from "react";
import { type AuthorizedFetch, errorMessage } from "../../lib/http";
import {
  type AgentInstallerBootstrap,
  type AgentPlatform,
  fetchInstallerBuild,
  isWindowsPlatform,
  linuxInstallCommand,
  macInstallCommand,
  saveEnrolledInstaller,
} from "./installer";

// Authorizes a one-time enrollment. For Windows it verifies the published
// installer first, so one the server can't serve yet, or that can't carry an
// enrollment, costs no authorization, and downloads it with the enrollment
// written in; for macOS and Linux it shows the terminal command that installs
// the Agent.
export function useInstallerDownload(authorizedFetch: AuthorizedFetch) {
  const [platform, setPlatform] = useState<AgentPlatform>("windows-x64");
  const [isDownloading, setIsDownloading] = useState(false);
  const [downloaded, setDownloaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [command, setCommand] = useState<string | null>(null);
  // The company the device joins; "" for none.
  const [companyId, setCompanyIdState] = useState("");

  // Counts what was chosen, so a download still on its way for an earlier
  // choice is dropped.
  const choice = useRef(0);

  // Forgets the installer made for what was chosen before: one made for
  // another company would enroll into that one.
  const clear = useCallback(() => {
    choice.current += 1;
    setIsDownloading(false);
    setDownloaded(false);
    setError(null);
    setCommand(null);
  }, []);

  // Starts a fresh "Add device" flow, enrolling into `company` if given.
  const reset = useCallback((company = "") => {
    setPlatform("windows-x64");
    setCompanyIdState(company);
    clear();
  }, [clear]);

  const changePlatform = useCallback((next: AgentPlatform) => {
    setPlatform(next);
    clear();
  }, [clear]);

  const setCompanyId = useCallback((next: string) => {
    setCompanyIdState(next);
    clear();
  }, [clear]);

  const download = async (event: FormEvent) => {
    event.preventDefault();
    const chosen = choice.current;
    const current = () => choice.current === chosen;
    setIsDownloading(true);
    setError(null);
    const authorize = async () => {
      const bootstrapResponse = await authorizedFetch("/v1/agent-installers", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ platform, company_id: companyId || null }),
      });
      if (!bootstrapResponse.ok) {
        throw new Error(await errorMessage(bootstrapResponse, "The Agent installer could not be authorized."));
      }
      return (await bootstrapResponse.json()) as AgentInstallerBootstrap;
    };
    try {
      if (!isWindowsPlatform(platform)) {
        const bootstrap = await authorize();
        if (!current()) return;
        setCommand((platform === "macos" ? macInstallCommand : linuxInstallCommand)(bootstrap.server, bootstrap));
        setDownloaded(true);
        return;
      }
      const build = await fetchInstallerBuild(platform);
      if (!current()) return;
      const bootstrap = await authorize();
      if (!current()) return;
      saveEnrolledInstaller(platform, build, bootstrap);
      setDownloaded(true);
    } catch (downloadError) {
      if (current()) setError(downloadError instanceof Error ? downloadError.message : "The Agent installer could not be created.");
    } finally {
      if (current()) setIsDownloading(false);
    }
  };

  return { platform, setPlatform: changePlatform, companyId, setCompanyId, isDownloading, downloaded, error, command, reset, download };
}
