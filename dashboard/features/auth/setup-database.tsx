import { LoaderCircle } from "lucide-react";
import { type FormEvent, useState } from "react";
import { NOT_A_LOGIN_PASSWORD } from "../../lib/autofill";
import { apiFetch, errorText, expectOk, jsonBody } from "../../lib/http";
import { FormError } from "./public-layout";
import type { Instance } from "./types";

const POLL_MS = 1000;
// A restart takes a few seconds, twice that when the server goes back to the
// database it had.
const LIMIT_MS = 45_000;

const wait = (ms: number) => new Promise((resolve) => window.setTimeout(resolve, ms));

type Database = NonNullable<Instance["setup"]>["database"];

// Resolves whether the server restarted with the other database.
async function restartedWith(wanted: Database) {
  const end = Date.now() + LIMIT_MS;
  while (Date.now() < end) {
    await wait(POLL_MS);
    try {
      const response = await apiFetch("/v1/instance");
      if (response.ok && ((await response.json()) as Instance).setup?.database === wanted) return true;
    } catch {
      // It's restarting.
    }
  }
  return false;
}

// Before the server has any data, the holder of the setup link may choose
// PostgreSQL for it instead of the file it keeps by itself.
export function SetupDatabase({ token, current, onChanged }: { token: string; current: Database; onChanged: () => Promise<unknown> }) {
  const [url, setUrl] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const choose = async (wanted: Database) => {
    setBusy(true);
    setError(null);
    try {
      const body = { token, url: wanted === "postgres" ? url.trim() : null };
      await expectOk(await apiFetch("/v1/setup/database", jsonBody(body)), "The database could not be changed.");
      if (await restartedWith(wanted)) await onChanged();
      else setError("The server didn't start with that database. Its log says why.");
    } catch (failure) {
      setError(errorText(failure, "MeshRMM could not be reached. Try again."));
    } finally {
      setBusy(false);
    }
  };

  if (current === "postgres") {
    return (
      <div className="form-stack">
        <p className="field-help">This server keeps its data in PostgreSQL. <button type="button" className="link-button" disabled={busy} onClick={() => void choose("sqlite")}>Use its own database instead</button></p>
        <FormError message={error} />
      </div>
    );
  }
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    void choose("postgres");
  };
  return (
    <details className="setup-database">
      <summary>Use PostgreSQL</summary>
      <form className="form-stack" onSubmit={onSubmit}>
        <p className="field-help">The server keeps its data in a file of its own, which suits most. To use an empty PostgreSQL database instead, choose it now: it can&apos;t be changed here later.</p>
        <label htmlFor="database-url">PostgreSQL address
          <input id="database-url" type="password" {...NOT_A_LOGIN_PASSWORD} required placeholder="postgres://user:password@host/database" value={url} onChange={(event) => setUrl(event.target.value)} />
        </label>
        <FormError message={error} />
        <div><button className="secondary-button" disabled={busy}>{busy && <LoaderCircle size={16} className="spin" />} {busy ? "Changing the database…" : "Use this database"}</button></div>
      </form>
    </details>
  );
}
