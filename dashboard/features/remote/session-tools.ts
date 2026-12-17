// The toolbox and stored credentials in a session (remote/src/toolbox.rs
// and stored_credentials.rs): the technician's scripts and library files
// from the website, which they run on or send to the device, and the
// credentials they fill into a sign-in prompt it shows. The page asks the
// server with the session's token; the server hands each run, file and
// credential to the Agent, so nothing crosses the WebRTC connection and the
// tools also work while it reconnects.
import { apiFetch, asSentence, RequestError } from "../../lib/http.ts";
import type { RunAs, ScriptLanguage, ScriptRun } from "../toolbox/model.ts";
import type { SessionBootstrap } from "./model.ts";

// A listing older than this is fetched again when its menu opens.
export const LISTING_MAX_AGE_MS = 30_000;
// Runs are followed this long at most; the website keeps the rest.
const RUN_FOLLOW_LIMIT_MS = 2 * 60 * 60_000;
const DELIVERY_FOLLOW_LIMIT_MS = 35 * 60_000;
const REQUEST_TIMEOUT_MS = 20_000;

export type SessionScript = { id: string; name: string; folder: string; language: ScriptLanguage; description: string; shared: boolean };
export type SessionFile = { id: string; name: string; folder: string; size_bytes: number; shared: boolean };
export type ToolboxListing = { scripts: SessionScript[]; files: SessionFile[] };
export type DeliveryStatus = "pending" | "delivered" | "failed" | "lost";
export type FileDelivery = { id: string; file_name: string; size_bytes: number; status: DeliveryStatus; path?: string; error?: string };
export type SessionCredential = { id: string; name: string; username: string; owner: string };
export type CredentialListing = { unavailable: string | null; credentials: SessionCredential[] };

// Something to tell the technician in a dialog: a run's output, or why a
// run or file failed.
export type ToolsEvent = { kind: "run"; run: ScriptRun } | { kind: "failed"; title: string; message: string };

export type ToolsSnapshot = {
  loading: boolean;
  // Why the listing couldn't be loaded.
  error: string | null;
  listing: ToolboxListing | null;
  // The latest run's or file's progress or outcome.
  status: string;
  // Runs and files in progress.
  busy: number;
  credentialsLoading: boolean;
  credentialsError: string | null;
  credentials: CredentialListing | null;
  // A credential is on its way to the prompt.
  filling: boolean;
  // The latest fill's progress or outcome.
  fillStatus: string;
  // Dialogs to show, oldest first.
  events: ToolsEvent[];
};

export const EMPTY_TOOLS: ToolsSnapshot = {
  loading: false,
  error: null,
  listing: null,
  status: "",
  busy: 0,
  credentialsLoading: false,
  credentialsError: null,
  credentials: null,
  filling: false,
  fillStatus: "",
  events: [],
};

// How long to wait before asking again about something that started
// `elapsedMs` ago: quickly at first, for short scripts.
export const pollInterval = (elapsedMs: number) => (elapsedMs < 15_000 ? 1_000 : 3_000);

// The server refused for good, as when the session ended.
export const isFinal = (error: unknown) => error instanceof RequestError && [400, 401, 403, 404, 410].includes(error.status);

// A run's outcome in a few words, as the native viewer says it.
export function runOutcome(run: Pick<ScriptRun, "status" | "exit_code">): string {
  switch (run.status) {
    case "pending":
      return "running";
    case "completed":
      return run.exit_code === undefined ? "finished" : `exit code ${run.exit_code}`;
    case "failed":
      return "couldn't run";
    case "timed_out":
      return "timed out";
    case "lost":
      return "no result";
  }
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

async function read<T>(response: Response, fallback: string): Promise<T> {
  // A fill answers with nothing.
  if (response.status === 204) return undefined as T;
  if (response.ok) return (await response.json()) as T;
  let message = fallback;
  let code: string | undefined;
  try {
    const body = (await response.json()) as { error?: unknown; code?: unknown };
    if (typeof body.error === "string" && body.error.trim()) message = asSentence(body.error);
    if (typeof body.code === "string") code = body.code;
  } catch {
    // No JSON.
  }
  throw new RequestError(message, response.status, code);
}

const messageOf = (error: unknown, fallback: string) => (error instanceof Error && error.message ? error.message : fallback);

export class SessionTools {
  readonly #bootstrap: () => SessionBootstrap | null;
  readonly #onChange: (snapshot: ToolsSnapshot) => void;
  #snapshot: ToolsSnapshot = EMPTY_TOOLS;
  #listedAt = 0;
  #credentialsAt = 0;
  #closed = false;

  constructor(bootstrap: () => SessionBootstrap | null, onChange: (snapshot: ToolsSnapshot) => void) {
    this.#bootstrap = bootstrap;
    this.#onChange = onChange;
  }

  get snapshot() {
    return this.#snapshot;
  }

  #update(change: Partial<ToolsSnapshot> | ((snapshot: ToolsSnapshot) => Partial<ToolsSnapshot>)) {
    if (this.#closed) return;
    this.#snapshot = { ...this.#snapshot, ...(typeof change === "function" ? change(this.#snapshot) : change) };
    this.#onChange(this.#snapshot);
  }

  async #request<T>(path: string[], init: RequestInit, fallback: string): Promise<T> {
    const bootstrap = this.#bootstrap();
    if (!bootstrap) throw new Error("The session hasn’t started yet.");
    const url = ["/v1/remote/sessions", encodeURIComponent(bootstrap.session_id), ...path.map(encodeURIComponent)].join("/");
    const headers = new Headers(init.headers);
    headers.set("Authorization", `Bearer ${bootstrap.signaling_token}`);
    const response = await apiFetch(url, { ...init, headers, signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
    return read<T>(response, fallback);
  }

  #post<T>(path: string[], body: unknown, fallback: string) {
    return this.#request<T>(path, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }, fallback);
  }

  // Loads the scripts and files, unless a recent listing is enough.
  async refresh(force = false) {
    if (this.#snapshot.loading || (!force && this.#snapshot.listing && Date.now() - this.#listedAt < LISTING_MAX_AGE_MS)) return;
    this.#update({ loading: true, error: null });
    try {
      const listing = await this.#request<ToolboxListing>(["toolbox"], {}, "The toolbox couldn’t be loaded.");
      this.#listedAt = Date.now();
      this.#update({ loading: false, listing });
    } catch (error) {
      this.#update({ loading: false, error: messageOf(error, "The toolbox couldn’t be loaded.") });
    }
  }

  // Polls `load` until `done` or `limitMs`; a refusal for good ends it.
  async #follow<T>(first: T, load: (value: T) => Promise<T>, done: (value: T) => boolean, limitMs: number): Promise<T> {
    let value = first;
    const started = Date.now();
    while (!done(value) && Date.now() - started < limitMs && !this.#closed) {
      await sleep(pollInterval(Date.now() - started));
      try {
        value = await load(value);
      } catch (error) {
        if (isFinal(error)) throw error;
        // Reconnecting sessions lose the network for a while; keep asking.
      }
    }
    return value;
  }

  #finish(status: string, event: ToolsEvent | null) {
    this.#update((snapshot) => ({ status, busy: Math.max(0, snapshot.busy - 1), events: event ? [...snapshot.events, event] : snapshot.events }));
  }

  runScript(script: SessionScript, runAs: RunAs) {
    const name = script.name;
    this.#update((snapshot) => ({ status: `Running ${name}…`, busy: snapshot.busy + 1 }));
    void (async () => {
      try {
        const started = await this.#post<ScriptRun>(["script-runs"], { script_id: script.id, run_as: runAs }, `Couldn’t run ${name}.`);
        const run = await this.#follow(
          started,
          (current) => this.#request<ScriptRun>(["script-runs", current.id], {}, `Couldn’t follow ${name}.`),
          (current) => current.status !== "pending",
          RUN_FOLLOW_LIMIT_MS,
        );
        if (run.status === "pending") {
          this.#finish(`${name} is still running. Its result will be in the website’s run history.`, null);
        } else {
          this.#finish(`${name}: ${runOutcome(run)}`, { kind: "run", run });
        }
      } catch (error) {
        const title = `Couldn’t run ${name}`;
        this.#finish(title, { kind: "failed", title, message: messageOf(error, title) });
      }
    })();
  }

  // Sends a library file to the signed-in user's Documents, or to Public
  // Documents from the background desktop, which shows them as its own.
  sendFile(file: SessionFile, background: boolean) {
    const name = file.name;
    this.#update((snapshot) => ({ status: `Sending ${name}…`, busy: snapshot.busy + 1 }));
    void (async () => {
      const title = `Couldn’t send ${name}`;
      try {
        const started = await this.#post<FileDelivery>(["file-deliveries"], { file_id: file.id, background }, title);
        const delivery = await this.#follow(
          started,
          (current) => this.#request<FileDelivery>(["file-deliveries", current.id], {}, title),
          (current) => current.status !== "pending",
          DELIVERY_FOLLOW_LIMIT_MS,
        );
        if (delivery.status === "delivered") {
          this.#finish(`Saved ${delivery.path ?? name}`, null);
          return;
        }
        const message = delivery.error
          ?? (delivery.status === "lost"
            ? "The remote computer didn’t say whether it saved the file. It may have gone offline."
            : delivery.status === "pending"
              ? "The remote computer hasn’t saved the file yet."
              : "The remote computer couldn’t save the file.");
        this.#finish(title, { kind: "failed", title, message });
      } catch (error) {
        this.#finish(title, { kind: "failed", title, message: messageOf(error, title) });
      }
    })();
  }

  // The dialog at the front was closed.
  dismissEvent() {
    this.#update((snapshot) => ({ events: snapshot.events.slice(1) }));
  }

  // Loads the stored credentials offered for the device, unless a recent
  // listing is enough.
  async refreshCredentials(force = false) {
    if (this.#snapshot.credentialsLoading || (!force && this.#snapshot.credentials && Date.now() - this.#credentialsAt < LISTING_MAX_AGE_MS)) return;
    this.#update({ credentialsLoading: true, credentialsError: null });
    try {
      const listing = await this.#request<{ unavailable?: string; credentials: SessionCredential[] }>(["credentials"], {}, "The stored credentials couldn’t be loaded.");
      this.#credentialsAt = Date.now();
      this.#update({ credentialsLoading: false, credentials: { unavailable: listing.unavailable ?? null, credentials: listing.credentials } });
    } catch (error) {
      this.#update({ credentialsLoading: false, credentialsError: messageOf(error, "The stored credentials couldn’t be loaded.") });
    }
  }

  // Has the Agent fill `credential` into the sign-in prompt it shows.
  fill(credential: SessionCredential) {
    if (this.#snapshot.filling) return;
    this.#update({ filling: true, fillStatus: `Filling “${credential.name}”…` });
    void (async () => {
      try {
        await this.#request<undefined>(["credentials", credential.id, "fill"], { method: "POST" }, `Couldn’t fill “${credential.name}”.`);
        this.#update({ filling: false, fillStatus: `Sent “${credential.name}” to the prompt. Review the account and sign in.` });
      } catch (error) {
        this.#update({ filling: false, fillStatus: `Couldn’t fill “${credential.name}”: ${messageOf(error, "the server refused")}` });
        // The credential may be gone, or the technician's permission.
        if (error instanceof RequestError && (error.status === 403 || error.status === 404)) void this.refreshCredentials(true);
      }
    })();
  }

  close() {
    this.#closed = true;
  }
}
