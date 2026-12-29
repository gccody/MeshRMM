import { type FormEvent, useId, useState } from "react";
import { LockedNote, TextField } from "./fields";
import { type SettingName, changedOnly, defaultMegabytes, defaultText, limitsChanges, limitsDraft } from "./model";
import { type FormProps, SaveRow, useSaving } from "./form-parts";

const SETTINGS: readonly SettingName[] = ["toolbox.max_file_bytes", "database.max_connections", "database.acquire_timeout_seconds", "database.write_timeout_seconds", "log.level", "log.format"];
const LOG_LEVELS: Record<string, string> = { error: "Errors", warn: "Warnings", info: "Normal", debug: "Detailed" };

export function LimitsForm({ page, save }: FormProps) {
  const id = useId();
  const [draft, setDraft] = useState(() => limitsDraft(page));
  const { busy, error, submit } = useSaving(save);
  const update = (change: Partial<typeof draft>) => setDraft((current) => ({ ...current, ...change }));
  const { locked, status } = page;
  const changes = changedOnly(limitsChanges(draft), page);
  const sqlite = status.database.backend === "sqlite";
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    void submit(changes);
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>Limits and logs</h2><p>MeshRMM {status.version}, with its data in {sqlite ? "SQLite" : "PostgreSQL"}. Files are in <code>{status.database.data_dir}</code> on the server.</p></div>
      <form className="form-stack form-narrow" onSubmit={onSubmit}>
        <LockedNote sources={SETTINGS.flatMap((name) => locked[name] ?? [])} />
        <TextField label="Largest toolbox file (MB)" type="number" min={1} value={draft.fileMegabytes} onChange={(fileMegabytes) => update({ fileMegabytes })} placeholder={defaultMegabytes(page)} disabled={Boolean(locked["toolbox.max_file_bytes"])} help="A reverse proxy in front may allow less." />
        <label htmlFor={`${id}-level`}>What the server logs
          <select id={`${id}-level`} value={draft.logLevel} onChange={(event) => update({ logLevel: event.target.value })} disabled={Boolean(locked["log.level"])}>
            <option value="">Default</option>
            {Object.entries(LOG_LEVELS).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
            {draft.logLevel && !(draft.logLevel in LOG_LEVELS) && <option value={draft.logLevel}>{draft.logLevel}</option>}
          </select>
        </label>
        <label htmlFor={`${id}-format`}>Log format
          <select id={`${id}-format`} value={draft.logFormat} onChange={(event) => update({ logFormat: event.target.value as "text" | "json" })} disabled={Boolean(locked["log.format"])}>
            <option value="text">Text</option>
            <option value="json">JSON, for log collectors</option>
          </select>
        </label>
        <details>
          <summary>Database limits</summary>
          <div className="form-stack">
            <TextField label={sqlite ? "Connections for reading" : "Connections"} type="number" min={1} value={draft.connections} onChange={(connections) => update({ connections })} placeholder={defaultText(page, "database.max_connections")} disabled={Boolean(locked["database.max_connections"])} />
            <TextField label="Wait for a connection (seconds)" type="number" min={1} value={draft.acquireSeconds} onChange={(acquireSeconds) => update({ acquireSeconds })} placeholder={defaultText(page, "database.acquire_timeout_seconds")} disabled={Boolean(locked["database.acquire_timeout_seconds"])} />
            {sqlite && <TextField label="Wait to write (seconds)" type="number" min={1} value={draft.writeSeconds} onChange={(writeSeconds) => update({ writeSeconds })} placeholder={defaultText(page, "database.write_timeout_seconds")} disabled={Boolean(locked["database.write_timeout_seconds"])} />}
          </div>
        </details>
        <SaveRow busy={busy} error={error} problem={null} changed={Object.keys(changes).length > 0} />
      </form>
    </section>
  );
}
