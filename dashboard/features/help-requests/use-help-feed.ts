import { useCallback, useEffect, useEffectEvent, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { AuthenticationRequired, type AuthorizedFetch, errorText } from "../../lib/http";
import { useWorkspace } from "../workspace/workspace-context";
import { fetchRequests } from "./help-requests-api";
import { type HelpEvent, type HelpRequest, applyRequest } from "./model";

type Queue = { requests: HelpRequest[] | null; error: string | null };

// The requests that haven't ended, held outside React so that an event
// re-renders only what shows them.
class QueueStore {
  #queue: Queue = { requests: null, error: null };
  #listeners = new Set<() => void>();

  get = () => this.#queue;

  set(queue: Queue) {
    this.#queue = queue;
    for (const listener of [...this.#listeners]) listener();
  }

  subscribe = (listener: () => void) => {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  };
}

export type HelpFeed = {
  // The requests that haven't ended; read with useHelpQueue.
  queue: QueueStore;
  // Hands the socket's help request events to the shell's listeners.
  handle: (event: HelpEvent) => void;
  // Calls `listener` with each event until the returned function runs.
  subscribe: (listener: (event: HelpEvent) => void) => () => void;
  // Reads the queue again.
  reload: () => Promise<void>;
};

// The queue the navigation counts and the Help requests page shows, kept
// current by the event socket. Users who can't open the socket (it needs
// devices.view) get it when they load it.
export function useHelpFeed({ enabled, authorizedFetch }: { enabled: boolean; authorizedFetch: AuthorizedFetch }): HelpFeed {
  const [queue] = useState(() => new QueueStore());
  const [listeners] = useState(() => new Set<(event: HelpEvent) => void>());
  const tickets = useRef(0);
  // What changed since the newest read was sent, which it may lack.
  const sinceRead = useRef<HelpRequest[]>([]);

  const reload = useCallback(async () => {
    if (!enabled) return;
    const ticket = ++tickets.current;
    sinceRead.current = [];
    try {
      const requests = await fetchRequests(authorizedFetch, false);
      if (ticket !== tickets.current) return;
      queue.set({ requests: sinceRead.current.reduce((current, request) => applyRequest(current, request, false), requests), error: null });
    } catch (failure) {
      if (ticket !== tickets.current || failure instanceof AuthenticationRequired) return;
      queue.set({ requests: queue.get().requests, error: errorText(failure, "The help requests could not be loaded.") });
    }
  }, [authorizedFetch, enabled, queue]);

  const handle = useCallback((event: HelpEvent) => {
    if (event.type === "help_requests_resync") void reload();
    else {
      sinceRead.current.push(event.request);
      const { requests, error } = queue.get();
      if (requests) queue.set({ requests: applyRequest(requests, event.request, false), error });
    }
    for (const listener of listeners) listener(event);
  }, [listeners, queue, reload]);

  useEffect(() => {
    if (enabled) void reload();
    else queue.set({ requests: null, error: null });
  }, [enabled, queue, reload]);

  const subscribe = useCallback((listener: (event: HelpEvent) => void) => {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  }, [listeners]);

  return useMemo(() => ({ queue, handle, subscribe, reload }), [queue, handle, subscribe, reload]);
}

// The requests that haven't ended, once known.
export function useHelpQueue(feed: HelpFeed) {
  return useSyncExternalStore(feed.queue.subscribe, feed.queue.get, feed.queue.get);
}

// Calls `listener` with each help request event while the page is open.
export function useHelpEvents(listener: (event: HelpEvent) => void) {
  const { help } = useWorkspace();
  const onEvent = useEffectEvent(listener);
  const { subscribe } = help;
  useEffect(() => subscribe((event) => onEvent(event)), [subscribe]);
}
