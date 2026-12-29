import assert from "node:assert/strict";
import test from "node:test";
import { RESUME_TIMEOUT_MS, parseResumed, resume } from "../features/remote/resume.ts";

const SESSION = {
  session_id: "s",
  signaling_token: "t",
  ice_servers: [],
  expires_at_unix_ms: 1,
  support_session: false,
  start_in_background: false,
};

// The browser's sockets, for the test to answer.
function browser(context) {
  const sockets = [];
  context.mock.timers.enable({ apis: ["setTimeout"] });
  globalThis.window = {
    location: { protocol: "https:", host: "rmm.example.com" },
    setTimeout: (...parameters) => setTimeout(...parameters),
    clearTimeout: (timer) => clearTimeout(timer),
  };
  globalThis.WebSocket = class {
    closed = false;
    constructor(url, protocols) {
      Object.assign(this, { url, protocols });
      sockets.push(this);
    }
    close() {
      this.closed = true;
    }
  };
  return sockets;
}

test("a session resumes over a socket of its own", async (context) => {
  const sockets = browser(context);
  const resumed = resume(SESSION);
  assert.equal(sockets[0].url, "wss://rmm.example.com/v1/remote/sessions/s/resume");
  assert.deepEqual(sockets[0].protocols, ["meshrmm.signal", "meshrmm.token.t"]);
  sockets[0].onmessage({ data: JSON.stringify({ status: 410, error: "the technician left" }) });
  assert.deepEqual(await resumed, { ended: { kind: "ended", reason: "the technician left" } });
  assert.equal(sockets[0].closed, true);
});

test("a server that doesn't answer is given up, and another socket tried", async (context) => {
  const sockets = browser(context);
  const silent = resume(SESSION);
  context.mock.timers.tick(RESUME_TIMEOUT_MS);
  assert.deepEqual(await silent, { unreachable: true });
  assert.equal(sockets[0].closed, true);

  const refused = resume(SESSION);
  sockets[1].onclose({ code: 1006 });
  assert.deepEqual(await refused, { unreachable: true });
});

test("the server's answer says whether the session goes on", () => {
  const resumed = parseResumed(JSON.stringify({ status: 200, session: SESSION }));
  assert.equal(resumed.bootstrap?.session_id, "s");
  assert.deepEqual(parseResumed(JSON.stringify({ status: 401, error: "no" })), { ended: { kind: "ended", reason: "no" } });
  assert.deepEqual(parseResumed(JSON.stringify({ status: 409, error: "the device is offline" })), { reason: "device_unavailable" });
  assert.deepEqual(parseResumed(JSON.stringify({ status: 429, error: "busy" })), { reason: null });
  for (const unreadable of ["", "null", "{}", "{", undefined, JSON.stringify({ status: 200 })]) {
    assert.deepEqual(parseResumed(unreadable), { reason: null });
  }
});
