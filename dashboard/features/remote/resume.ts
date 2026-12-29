// Resuming a session whose connection was lost.
import {
  type Failure,
  type ReconnectReason,
  type SessionBootstrap,
  parseBootstrap,
  resumeFailureReason,
  resumeSocketUrl,
  signalProtocols,
} from "./model.ts";

// How long the server may take to answer.
export const RESUME_TIMEOUT_MS = 10_000;

// What resuming the session found: the bootstrap to go on with, the end
// of the session, that the server couldn't be reached, or, when it couldn't
// resume the session now, what that says about why.
export type Resumed = { bootstrap: SessionBootstrap } | { ended: Failure } | { unreachable: true } | { reason: ReconnectReason | null };

// What the server answered, a message of its own (server/src/api/remote.rs).
export function parseResumed(data: unknown): Resumed {
  let answer: { status?: unknown; session?: unknown; error?: unknown };
  try {
    const value: unknown = JSON.parse(typeof data === "string" ? data : "");
    if (!value || typeof value !== "object") return { reason: null };
    answer = value;
    if (answer.status === 200) return { bootstrap: parseBootstrap(answer.session) };
  } catch {
    return { reason: null };
  }
  if (typeof answer.status !== "number") return { reason: null };
  if ([400, 401, 403, 404, 410].includes(answer.status)) {
    return { ended: { kind: "ended", reason: typeof answer.error === "string" ? answer.error : "" } };
  }
  return { reason: resumeFailureReason(answer.status) };
}

// Asks the server to resume the session, which gives both ends new relay
// credentials and has the Agent start its side again.
//
// Over a WebSocket, because a browser opens a new connection for each. A
// request goes on the connection that is open already, which likely died
// with the session's, and Firefox puts later requests on it too for a minute
// or more, even once the first was given up.
export function resume(bootstrap: SessionBootstrap): Promise<Resumed> {
  return new Promise((resolve) => {
    const ws = new WebSocket(resumeSocketUrl(window.location, bootstrap.session_id), signalProtocols(bootstrap.signaling_token));
    const done = (resumed: Resumed) => {
      window.clearTimeout(timer);
      ws.onmessage = ws.onclose = null;
      ws.close();
      resolve(resumed);
    };
    const timer = window.setTimeout(() => done({ unreachable: true }), RESUME_TIMEOUT_MS);
    ws.onmessage = (event) => done(parseResumed(event.data));
    ws.onclose = () => done({ unreachable: true });
  });
}
