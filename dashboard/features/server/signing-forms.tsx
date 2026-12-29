import { CircleAlert, CircleCheck, LoaderCircle } from "lucide-react";
import { type FormEvent, useState } from "react";
import { asSentence } from "../../lib/http";
import { Choice, FileField, LockedNote, SecretField, TextField } from "./fields";
import { type SigningState, type WindowsDraft, changedOnly, macosChanges, macosDraft, macosProblem, windowsChanges, windowsDraft, windowsProblem } from "./model";
import { type FormProps, SaveRow, formKey, useSaving } from "./form-parts";

const WINDOWS_METHODS: readonly { value: WindowsDraft["method"]; label: string; detail: string }[] = [
  { value: "none", label: "Don't sign", detail: "Windows warns people who download the Agent or the Remote app." },
  { value: "certificate", label: "A certificate file", detail: "A code signing certificate with its private key, as .pfx, .p12 or PEM." },
  { value: "trusted_signing", label: "Azure Trusted Signing", detail: "The key stays with Microsoft, and the server asks for each signature." },
];

export function SigningForms({ page, save }: FormProps) {
  return (
    <>
      <WindowsForm key={formKey(page, ["downloads.windows_signing"])} page={page} save={save} />
      <MacosForm key={formKey(page, ["downloads.macos_signing"])} page={page} save={save} />
    </>
  );
}

function WindowsForm({ page, save }: FormProps) {
  const [draft, setDraft] = useState(() => windowsDraft(page));
  const { busy, error, submit } = useSaving(save);
  const update = (change: Partial<typeof draft>) => setDraft((current) => ({ ...current, ...change }));
  const locked = page.locked["downloads.windows_signing"];
  const changes = changedOnly(windowsChanges(draft), page);
  const problem = windowsProblem(draft);
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!problem) void submit(changes);
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>Windows</h2><p>Sign the Windows Agent and Remote app with your company&apos;s certificate, so Windows shows your name and warns less.</p></div>
      <Signing state={page.status.windows_signing} release={page.status.release} />
      <form className="form-stack" onSubmit={onSubmit}>
        <LockedNote sources={locked ? [locked] : []} />
        <fieldset className="form-stack" disabled={Boolean(locked)}>
          <Choice legend="Sign with" value={draft.method} options={WINDOWS_METHODS} onChange={(method) => update({ method })} />
          {draft.method === "certificate" && (
            <>
              <FileField label="Certificate" accept=".pfx,.p12,.pem,.crt,.cer" value={draft.certificate} onChange={(certificate) => update({ certificate })} help="With intermediate certificates, if it has any." />
              <SecretField label="Certificate's password" optional value={draft.password} onChange={(password) => update({ password })} />
              <FileField label="Private key" optional accept=".pem,.key" value={draft.key} onChange={(key) => update({ key })} help="Only if a PEM certificate doesn't have it inside." />
            </>
          )}
          {draft.method === "trusted_signing" && (
            <>
              <TextField label="Endpoint" value={draft.endpoint} onChange={(endpoint) => update({ endpoint })} placeholder="https://eus.codesigning.azure.net" />
              <TextField label="Trusted Signing account" value={draft.account} onChange={(account) => update({ account })} />
              <TextField label="Certificate profile" value={draft.profile} onChange={(profile) => update({ profile })} />
              <TextField label="Directory (tenant) ID" value={draft.tenantId} onChange={(tenantId) => update({ tenantId })} />
              <TextField label="Application (client) ID" value={draft.clientId} onChange={(clientId) => update({ clientId })} help={<>A Microsoft Entra application with the profile&apos;s &ldquo;Trusted Signing Certificate Profile Signer&rdquo; role.</>} />
              <SecretField label="Client secret" value={draft.clientSecret} onChange={(clientSecret) => update({ clientSecret })} />
            </>
          )}
          {draft.method !== "none" && (
            <details>
              <summary>Time stamps and other options</summary>
              <div className="form-stack">
                <TextField label="Time-stamping service" value={draft.timestampUrl} onChange={(timestampUrl) => update({ timestampUrl })} placeholder={draft.method === "certificate" ? "http://timestamp.digicert.com" : "https://timestamp.acs.microsoft.com"} help="Dates signatures, so they stay valid after the certificate expires." />
                <FileField label="Its root certificates" optional accept=".pem,.crt,.cer" value={draft.timestampRoots} onChange={(timestampRoots) => update({ timestampRoots })} help="PEM, needed for services other than DigiCert's and Microsoft's." />
                {draft.method === "trusted_signing" && <TextField label="Microsoft Entra sign-in address" value={draft.authority} onChange={(authority) => update({ authority })} placeholder="https://login.microsoftonline.com" />}
              </div>
            </details>
          )}
        </fieldset>
        <SaveRow busy={busy} error={error} problem={problem} changed={!locked && Object.keys(changes).length > 0} />
      </form>
    </section>
  );
}

function MacosForm({ page, save }: FormProps) {
  const [draft, setDraft] = useState(() => macosDraft(page));
  const { busy, error, submit } = useSaving(save);
  const update = (change: Partial<typeof draft>) => setDraft((current) => ({ ...current, ...change }));
  const locked = page.locked["downloads.macos_signing"];
  const changes = changedOnly(macosChanges(draft), page);
  const problem = macosProblem(draft);
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!problem) void submit(changes);
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>macOS</h2><p>Sign the macOS Agent and Remote app with your company&apos;s Apple Developer ID. macOS keeps the permissions people grant them through updates only when they&apos;re signed.</p></div>
      <Signing state={page.status.macos_signing} release={page.status.release} />
      <form className="form-stack" onSubmit={onSubmit}>
        <LockedNote sources={locked ? [locked] : []} />
        <fieldset className="form-stack" disabled={Boolean(locked)}>
          <label className="checkbox-row">
            <input type="checkbox" checked={draft.enabled} onChange={(event) => update({ enabled: event.target.checked })} />
            <span><strong>Sign the macOS builds</strong>Needs a paid Apple Developer account.</span>
          </label>
          {draft.enabled && (
            <>
              <FileField label="Developer ID Application certificate" accept=".p12,.pfx" value={draft.certificate} onChange={(certificate) => update({ certificate })} help="A .p12 file with its private key, exported from Keychain Access." />
              <SecretField label="Certificate's password" value={draft.password} onChange={(password) => update({ password })} />
              <FileField label="App Store Connect API key" optional accept=".json" value={draft.notaryKey} onChange={(notaryKey) => update({ notaryKey })} help={<>As <code>rcodesign encode-app-store-connect-api-key</code> writes it. Apple notarizes the builds with it; otherwise macOS blocks the Remote app when it&apos;s first opened.</>} />
            </>
          )}
        </fieldset>
        <SaveRow busy={busy} error={error} problem={problem} changed={!locked && (Object.keys(changes).length > 0 || (draft.enabled && problem !== null))} />
      </form>
    </section>
  );
}

function Signing({ state, release }: { state: SigningState | null; release: string | null }) {
  if (!state) return null;
  if (!release) return <p className="field-help">This server has no Agent or Remote app downloads to sign.</p>;
  if (state.state === "failed") return <div className="error-banner" role="alert"><CircleAlert size={17} aria-hidden="true" /><span>Signing failed, so the builds can&apos;t be downloaded. {asSentence(state.error)}</span></div>;
  return state.state === "signed"
    ? <p className="server-state ok"><CircleCheck size={16} aria-hidden="true" /><span>Release {release} is signed</span></p>
    : <p className="server-state" role="status"><LoaderCircle size={16} className="spin" aria-hidden="true" /><span>Signing release {release}. Its downloads wait until that&apos;s done.</span></p>;
}
