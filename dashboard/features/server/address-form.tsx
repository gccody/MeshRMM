import { CircleAlert, ShieldCheck } from "lucide-react";
import { type FormEvent, useState } from "react";
import { formatDateTime } from "../../lib/format";
import { asSentence } from "../../lib/http";
import { Choice, FileField, ListField, LockedNote, TextField } from "./fields";
import { type ServerPage, type Tls, addressChanges, addressDraft, addressProblem, changedOnly, defaultText } from "./model";
import { type FormProps, SaveRow, useSaving } from "./form-parts";

const MODES: readonly { value: Tls["mode"]; label: string; detail: string }[] = [
  { value: "acme", label: "Get a certificate automatically", detail: "Free, from Let's Encrypt, and renewed by itself. The address must be a DNS name that leads to this server, and port 443 must be open to the internet." },
  { value: "proxy", label: "A reverse proxy has the certificate", detail: "For nginx, Caddy, Traefik, a tunnel and the like in front of this server." },
  { value: "files", label: "Use my own certificate", detail: "Upload it, or name files on the server, which are read again when they change." },
  { value: "self_signed", label: "None yet", detail: "The server uses a certificate it made itself. Browsers warn about it, and Agents don't connect." },
];

export function AddressForm({ page, save }: FormProps) {
  const [draft, setDraft] = useState(() => addressDraft(page, window.location.origin));
  const { busy, error, submit } = useSaving(save);
  const update = (change: Partial<typeof draft>) => setDraft((current) => ({ ...current, ...change }));
  const { locked } = page;
  const changes = changedOnly(addressChanges(draft), page);
  const problem = addressProblem(draft);
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!problem) void submit(changes);
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>Address and HTTPS</h2><p>Where people, Agents and the Remote app reach this server.</p></div>
      <Certificate page={page} />
      <form className="form-stack" onSubmit={onSubmit}>
        <LockedNote sources={[locked.public_url, locked.tls, locked["http.listen"]].filter((source) => source !== undefined)} />
        <TextField
          label="Server address" value={draft.publicUrl} onChange={(publicUrl) => update({ publicUrl })} placeholder="https://rmm.example.com" disabled={Boolean(locked.public_url)}
          help={page.status.public_url ? "Enrolled devices keep connecting to the address they were enrolled with." : "Devices keep the address they're enrolled with, so choose one that will last."}
        />
        <Choice legend="HTTPS" value={draft.mode} options={MODES} onChange={(mode) => update({ mode })} disabled={Boolean(locked.tls)} />
        {!locked.tls && draft.mode === "acme" && (
          <>
            <TextField label="Contact email (optional)" type="email" value={draft.email} onChange={(email) => update({ email })} help="Let's Encrypt may write to it about problems with the certificate." />
            <details>
              <summary>More certificate options</summary>
              <div className="form-stack">
                <ListField label="Names on the certificate" value={draft.domains} onChange={(domains) => update({ domains })} help="One a line. Leave empty for the server address's name." />
                <TextField label="ACME directory" value={draft.directoryUrl} onChange={(directoryUrl) => update({ directoryUrl })} placeholder="https://acme-v02.api.letsencrypt.org/directory" help="Another certificate authority's, if not Let's Encrypt." />
              </div>
            </details>
          </>
        )}
        {!locked.tls && draft.mode === "files" && (
          <>
            <FileField label="Certificate" accept=".pem,.crt,.cer" value={draft.certificate} onChange={(certificate) => update({ certificate })} help="PEM, with any intermediate certificates after it." />
            <FileField label="Private key" accept=".pem,.key" value={draft.key} onChange={(key) => update({ key })} help="PEM, not encrypted." />
          </>
        )}
        {!locked.tls && draft.mode === "proxy" && (
          <ListField label="The proxy's addresses" value={draft.proxies} onChange={(proxies) => update({ proxies })} help={<>IP addresses or networks, one a line. The server believes what they say about who is connecting.{page.status.connection.proxy && <> This page came through <code>{page.status.connection.proxy}</code>.</>}</>} />
        )}
        <details>
          <summary>Listening address</summary>
          <div className="form-stack">
            <TextField label="Listen on" value={draft.listen} onChange={(listen) => update({ listen })} placeholder={page.status.listening ?? defaultText(page, "http.listen")} disabled={Boolean(locked["http.listen"])} help="The IP address and port on this machine. With Docker, change the published port instead." />
          </div>
        </details>
        <SaveRow busy={busy} error={error} problem={problem} changed={Object.keys(changes).length > 0} />
      </form>
    </section>
  );
}

function Certificate({ page }: { page: ServerPage }) {
  const { certificate } = page.status;
  const mode = page.settings.tls?.mode;
  if (certificate.error) {
    return <div className="error-banner" role="alert"><CircleAlert size={17} aria-hidden="true" /><span>{mode === "acme" ? "There is no certificate yet; the server keeps trying." : "The certificate can't be used."} {asSentence(certificate.error)}</span></div>;
  }
  if (certificate.self_signed) {
    return mode === "acme" ? <p role="status" className="field-help">Waiting for the certificate…</p> : null;
  }
  return (
    <p className="server-state ok"><ShieldCheck size={16} aria-hidden="true" /><span>Certificate for {certificate.names.join(", ")}{certificate.expires_at !== null && `, valid until ${formatDateTime(certificate.expires_at)}`}</span></p>
  );
}
