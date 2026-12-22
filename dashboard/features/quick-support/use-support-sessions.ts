import { useCallback, useEffect, useState } from "react";
import { AuthenticationRequired, type AuthorizedFetch, errorText, expectJson } from "../../lib/http";
import type { SupportSession } from "./model";

const POLL_MS = 3_000;

// The open support sessions, asked for again every few seconds while the
// page shows: few people have this page open, and for a short time.
export function useSupportSessions(authorizedFetch: AuthorizedFetch, enabled = true) {
  const [sessions, setSessions] = useState<SupportSession[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      const response = await authorizedFetch("/v1/quick-support");
      const list = await expectJson<{ sessions: SupportSession[] }>(response, "The support sessions could not be loaded.");
      setSessions(list.sessions);
      setError(null);
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The support sessions could not be loaded."));
    }
  }, [authorizedFetch]);

  useEffect(() => {
    if (!enabled) return;
    let stopped = false;
    let timer = 0;
    const poll = async () => {
      if (!document.hidden) await refresh();
      if (!stopped) timer = window.setTimeout(() => void poll(), POLL_MS);
    };
    void poll();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [enabled, refresh]);

  return { sessions, error, refresh };
}
