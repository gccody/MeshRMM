
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AuthenticationRequired, type AuthorizedFetch, errorMessage, expectJson, jsonBody } from "../../lib/http";
import type { Agent } from "../agents/types";
import { remoteViewerLink, videoPreferenceKey } from "./remote-link";
import { type ViewerLaunchOutcome, browserLaunchEnv, openExternalLink, watchViewerLaunch } from "./viewer-launch";

type Options = {
  authorizedFetch: AuthorizedFetch;
  reportError: (message: string | null) => void;
};

// What a remote session is with: a device, or the computer of a Quick
// Support session, which isn't one.
export type RemoteTarget = Pick<Agent, "id" | "name" | "connected"> & { support?: boolean };

// The latest Connect: "opening" until the handoff is created and the page shows
// (or doesn't show) that the viewer took over.
export type ViewerLaunch = {
  attempt: number;
  agentId: string;
  agentName: string;
  // The computer of a Quick Support session, listed on that page.
  support: boolean;
  background: boolean;
  // Why the technician connected, for the device user's approval prompt.
  reason: string;
  // The claimed help request it answers, whose user isn't asked again.
  helpRequestId?: string;
  phase: "opening" | "blocked" | ViewerLaunchOutcome | { error: string };
};

type Handoff = { handoff_token: string; api_url: string };

// A single-use handoff that starts a remote session with the computer, for
// the native viewer or the browser's.
export async function requestHandoff(authorizedFetch: AuthorizedFetch, target: Pick<RemoteTarget, "id" | "support">, startInBackground: boolean, reason: string, helpRequestId?: string) {
  const response = target.support
    ? await authorizedFetch(`/v1/quick-support/${encodeURIComponent(target.id)}/handoff`, jsonBody({ reason }))
    : await authorizedFetch("/v1/remote/handoffs", jsonBody({ device_id: target.id, start_in_background: startInBackground, reason, help_request_id: helpRequestId }));
  return expectJson<Handoff>(response, "The remote session could not be started.");
}

// Closes a device's active remote session and says how that went.
function useSessionClose({ authorizedFetch, reportError }: Options) {
  const [closingId, setClosingId] = useState<string | null>(null);
  const [sessionNotice, setSessionNotice] = useState<string | null>(null);

  const closeSession = useCallback(async (agent: Agent) => {
    setClosingId(agent.id);
    reportError(null);
    setSessionNotice(null);
    try {
      const response = await authorizedFetch(`/v1/agents/${encodeURIComponent(agent.id)}/close-session`, { method: "POST" });
      if (!response.ok) throw new Error(await errorMessage(response, "The remote session could not be closed."));
      const result = (await response.json()) as { closed: boolean };
      setSessionNotice(result.closed
        ? `Closed the remote session for ${agent.name}. You can connect again.`
        : `${agent.name} has no active remote session. You can connect now.`);
    } catch (requestError) {
      if (!(requestError instanceof AuthenticationRequired)) {
        reportError(requestError instanceof Error ? requestError.message : "The remote session could not be closed.");
      }
    } finally {
      setClosingId(null);
    }
  }, [authorizedFetch, reportError]);

  return { closingId, sessionNotice, setSessionNotice, closeSession };
}

// Starts remote sessions through a one-time handoff to the native viewer, and
// closes a device's active session.
export function useRemoteHandoff({ authorizedFetch, reportError, userId }: Options & { userId: string }) {
  const [launch, setLaunch] = useState<ViewerLaunch | null>(null);
  const { closingId, sessionNotice, setSessionNotice, closeSession } = useSessionClose({ authorizedFetch, reportError });
  // Each Connect supersedes the previous one, including its launch watcher.
  const attempts = useRef(0);
  const cancelWatch = useRef<(() => void) | null>(null);

  useEffect(() => () => {
    attempts.current += 1;
    cancelWatch.current?.();
    cancelWatch.current = null;
  }, []);

  const connect = useCallback(async (agent: RemoteTarget, startInBackground = false, reason = "", helpRequestId?: string) => {
    setSessionNotice(null);
    if (!agent.connected) return;
    cancelWatch.current?.();
    cancelWatch.current = null;
    const attempt = ++attempts.current;
    setLaunch({ attempt, agentId: agent.id, agentName: agent.name, support: agent.support === true, background: startInBackground, reason, helpRequestId, phase: "opening" });
    reportError(null);
    try {
      const handoff = await requestHandoff(authorizedFetch, agent, startInBackground, reason, helpRequestId);
      if (attempt !== attempts.current) return;
      // Watch first: a viewer that is already running can take focus before
      // assign() returns.
      cancelWatch.current = watchViewerLaunch(browserLaunchEnv(), (phase) => {
        setLaunch((current) => (current?.attempt === attempt ? { ...current, phase } : current));
      });
      try {
        const videoKey = videoPreferenceKey(window.location.origin, userId, agent, startInBackground);
        openExternalLink(remoteViewerLink(handoff.handoff_token, handoff.api_url, agent.id, videoKey));
      } catch {
        // A browser or policy can block an app link outright. Never show a
        // browser exception which may include the single-use handoff URL.
        cancelWatch.current();
        cancelWatch.current = null;
        setLaunch((current) => (current?.attempt === attempt ? { ...current, phase: "blocked" } : current));
      }
    } catch (requestError) {
      if (attempt !== attempts.current) return;
      if (requestError instanceof AuthenticationRequired) {
        setLaunch(null);
        return;
      }
      const error = requestError instanceof TypeError
        ? "Couldn’t reach the server. Check your connection and try again."
        : requestError instanceof Error ? requestError.message : "The remote session could not be started.";
      setLaunch((current) => current?.attempt === attempt ? { ...current, phase: { error } } : current);
    }
  }, [authorizedFetch, reportError, setSessionNotice, userId]);

  // Hides the launch notice and stops watching for the viewer.
  const dismissLaunch = useCallback(() => {
    attempts.current += 1;
    cancelWatch.current?.();
    cancelWatch.current = null;
    setLaunch(null);
  }, []);

  // Always a fresh handoff: tokens are single-use and expire after a minute.
  // `find` looks the computer up as it is now.
  const retryLaunch = useCallback((find: (id: string) => RemoteTarget | undefined) => {
    if (!launch) return;
    const agent = find(launch.agentId);
    if (!agent?.connected) {
      dismissLaunch();
      reportError(`${agent?.name ?? launch.agentName} is not online, so a remote session cannot start. Connect when it is back online.`);
      return;
    }
    void connect(agent, launch.background, launch.reason, launch.helpRequestId);
  }, [connect, dismissLaunch, launch, reportError]);

  const opening = launch?.phase === "opening" ? launch : null;
  const connectingId = opening?.agentId ?? null;
  const connectingBackgroundId = opening?.background ? opening.agentId : null;
  return useMemo(() => ({
    connectingId,
    connectingBackgroundId,
    closingId,
    sessionNotice,
    launch,
    connect,
    closeSession,
    dismissLaunch,
    retryLaunch,
  }), [closeSession, closingId, connect, connectingBackgroundId, connectingId, dismissLaunch, launch, retryLaunch, sessionNotice]);
}
