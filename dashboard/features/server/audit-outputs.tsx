import { useConfirmation } from "../../lib/confirmation";
import { Plus, Trash2 } from "lucide-react";
import { type FormEvent, useId, useState } from "react";
import { FileField, LockedNote, TextField } from "./fields";
import { type AuditOutput, type OutputDraft, NEW_OUTPUT, auditOutputs, outputChanges, outputProblem } from "./model";
import { type FormProps, SaveRow, useSaving } from "./form-parts";

const PROTOCOLS: Record<OutputDraft["protocol"], string> = {
  tls: "TLS",
  tcp: "TCP: unencrypted",
  udp: "UDP: unencrypted, and events may get lost",
  unix: "A socket on the server",
};

const describe = (output: AuditOutput) => output.file ?? output.syslog ?? "";

export function AuditOutputs({ page, save }: FormProps) {
  const confirmAction = useConfirmation();
  const [draft, setDraft] = useState<OutputDraft | null>(null);
  const { busy, error, submit } = useSaving(save);
  const outputs = auditOutputs(page.settings);
  const locked = outputs.filter(({ setting }) => page.locked[setting]);
  const update = (change: Partial<OutputDraft>) => setDraft((current) => (current ? { ...current, ...change } : current));
  const problem = draft && outputProblem(draft, outputs.map(({ name }) => name));
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (draft && !problem) void submit(outputChanges(draft));
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>Audit log</h2><p>Send every event to a syslog collector or a file as well, so there is a copy nobody on this website can change.</p></div>
      <LockedNote sources={locked.flatMap(({ setting }) => page.locked[setting] ?? [])} />
      {outputs.length === 0 && !draft && <p className="field-help">The log is kept only on this server.</p>}
      {outputs.length > 0 && (
        <ul className="session-list">
          {outputs.map(({ name, setting, output }) => (
            <li key={name}>
              <div><strong>{name}</strong><span>{describe(output)}</span></div>
              {!page.locked[setting] && (
                <button type="button" className="secondary-button" disabled={busy} aria-label={`Remove ${name}`} onClick={async () => {
                  if (await confirmAction("Stop sending", `Stop sending the audit log to ${name}?`)) void submit({ [setting]: null });
                }}><Trash2 size={15} /> Remove</button>
              )}
            </li>
          ))}
        </ul>
      )}
      {!draft
        ? <>{error && <p role="alert" className="form-error">{error}</p>}<div><button type="button" className="secondary-button" onClick={() => setDraft(NEW_OUTPUT)}><Plus size={15} /> Add an output</button></div></>
        : (
          <form className="form-stack form-narrow" onSubmit={onSubmit}>
            <OutputFields draft={draft} update={update} />
            <SaveRow busy={busy} error={error} problem={problem} changed={draft !== NEW_OUTPUT} />
            <div><button type="button" className="link-button" onClick={() => setDraft(null)} disabled={busy}>Cancel</button></div>
          </form>
        )}
    </section>
  );
}

function OutputFields({ draft, update }: { draft: OutputDraft; update: (change: Partial<OutputDraft>) => void }) {
  const id = useId();
  const stream = draft.protocol === "tls" || draft.protocol === "tcp";
  return (
    <>
      <TextField label="Name" value={draft.name} onChange={(name) => update({ name })} placeholder="siem" />
      <label htmlFor={`${id}-kind`}>Send to
        <select id={`${id}-kind`} value={draft.kind} onChange={(event) => update({ kind: event.target.value as OutputDraft["kind"] })}>
          <option value="syslog">A syslog collector</option>
          <option value="file">A file on the server</option>
        </select>
      </label>
      {draft.kind === "file"
        ? <TextField label="File" value={draft.file} onChange={(file) => update({ file })} placeholder="/var/log/meshrmm/audit.jsonl" help="Gets a line of JSON for each event. The server must be able to write there." />
        : (
          <>
            <label htmlFor={`${id}-protocol`}>Over
              <select id={`${id}-protocol`} value={draft.protocol} onChange={(event) => update({ protocol: event.target.value as OutputDraft["protocol"] })}>
                {Object.entries(PROTOCOLS).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
              </select>
            </label>
            <TextField label={draft.protocol === "unix" ? "Socket" : "Collector"} value={draft.target} onChange={(target) => update({ target })} placeholder={draft.protocol === "unix" ? "/dev/log" : draft.protocol === "tls" ? "logs.example.com:6514" : "logs.example.com:514"} />
            {stream && (
              <label className="checkbox-row">
                <input type="checkbox" checked={draft.framing === "newline"} onChange={(event) => update({ framing: event.target.checked ? "newline" : "octet_counting" })} />
                <span><strong>End messages with a new line</strong>For collectors that don&apos;t read their length first.</span>
              </label>
            )}
            {draft.protocol === "tls" && (
              <>
                <FileField label="Certificate authority" optional accept=".pem,.crt,.cer" value={draft.ca} onChange={(ca) => update({ ca })} help="PEM, if the collector's certificate isn't publicly trusted." />
                <FileField label="Client certificate" optional accept=".pem,.crt,.cer" value={draft.certificate} onChange={(certificate) => update({ certificate })} help="PEM, if the collector asks for one." />
                <FileField label="Client certificate's key" optional accept=".pem,.key" value={draft.key} onChange={(key) => update({ key })} />
              </>
            )}
          </>
        )}
    </>
  );
}
