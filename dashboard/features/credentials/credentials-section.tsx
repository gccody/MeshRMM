import { NOT_A_LOGIN_FIELD, NOT_A_LOGIN_PASSWORD } from "../../lib/autofill";
import { useConfirmation } from "../../lib/confirmation";
import { CircleAlert, LoaderCircle, Pencil, Plus, Trash2, X } from "lucide-react";
import { type FormEvent, type RefObject, useCallback, useId, useRef, useState } from "react";
import { Link } from "react-router";
import { formatDateTime, formatRelative } from "../../lib/format";
import { AuthenticationRequired, RequestError, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useResource } from "../../lib/use-resource";
import { useWorkspace } from "../workspace/workspace-context";
import { type CredentialOwner, createCredential, deleteCredential, fetchCredentials, updateCredential } from "./credentials-api";
import {
  type CredentialDraft,
  MAX_PASSWORD_UNITS,
  MAX_USERNAME_UNITS,
  type StoredCredential,
  credentialInput,
  nameTaken,
  sortCredentials,
} from "./model";

const companyPath = (id: string) => `/company?id=${encodeURIComponent(id)}`;

function Changed({ credential }: { credential: StoredCredential }) {
  return (
    <span className="meta-text">
      {credential.updated_by ? `Changed by ${credential.updated_by.name} ` : "Changed "}
      <time dateTime={new Date(credential.updated_at).toISOString()} title={formatDateTime(credential.updated_at)}>{formatRelative(credential.updated_at)}</time>
    </span>
  );
}

// Adds a credential to the owner, or changes one of its own. The password
// is never shown or prefilled; leaving it blank on a change keeps it.
function CredentialDialog({ owner, credential, existing, returnFocus, onClose, onSaved }: {
  owner: CredentialOwner;
  credential: StoredCredential | null;
  existing: readonly StoredCredential[];
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
  onSaved: (credential: StoredCredential) => void;
}) {
  const { authorizedFetch } = useWorkspace();
  const titleId = useId();
  const passwordHelpId = useId();
  const editing = credential !== null;
  const [draft, setDraft] = useState<CredentialDraft>({ name: credential?.name ?? "", username: credential?.username ?? "", password: "" });
  const [attempted, setAttempted] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const checked = credentialInput(draft, editing);
  const problem = "problem" in checked ? checked.problem
    : nameTaken(existing, draft.name, owner.kind, credential?.id) ? `Another of this ${owner.kind}’s credentials is called “${draft.name.trim()}”.`
    : null;
  const update = (change: Partial<CredentialDraft>) => {
    setDraft((current) => ({ ...current, ...change }));
    setError(null);
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setAttempted(true);
    if (problem || !("input" in checked)) return;
    setBusy(true);
    setError(null);
    try {
      const { input } = checked;
      const saved = credential
        ? await updateCredential(authorizedFetch, credential.id, input)
        : await createCredential(authorizedFetch, owner, { ...input, password: input.password ?? "" });
      onSaved(saved);
      onClose();
    } catch (failure) {
      if (failure instanceof AuthenticationRequired) return;
      setError(failure instanceof RequestError && failure.code === "name_taken"
        ? `Another of this ${owner.kind}’s credentials is called “${draft.name.trim()}”.`
        : errorText(failure, "The credential could not be saved."));
      setBusy(false);
    }
  };

  const shown = error ?? (attempted ? problem : null);
  return (
    <ModalDialog className="dialog" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{credential ? `Edit ${credential.name}` : "Add a credential"}</h2>
      <form className="form-stack" onSubmit={(event) => void submit(event)} noValidate>
        <label>Name<input required value={draft.name} disabled={busy} onChange={(event) => update({ name: event.target.value })} placeholder="Local admin" {...NOT_A_LOGIN_FIELD} /></label>
        <label>Username
          <input required maxLength={MAX_USERNAME_UNITS} value={draft.username} disabled={busy} onChange={(event) => update({ username: event.target.value })} placeholder=".\Administrator" {...NOT_A_LOGIN_FIELD} spellCheck={false} autoCapitalize="off" />
          <small className="field-help">As Windows takes it: <code>.\Administrator</code> for a local account, <code>CONTOSO\admin</code> or <code>admin@contoso.com</code> for a domain account. A Mac or Linux computer takes <code>.\name</code> as the account <code>name</code>.</small>
        </label>
        <label>{editing ? "Change password" : "Password"}
          <input
            type="password"
            {...NOT_A_LOGIN_PASSWORD}
            required={!editing}
            maxLength={MAX_PASSWORD_UNITS}
            value={draft.password}
            disabled={busy}
            onChange={(event) => update({ password: event.target.value })}
            placeholder={editing ? "Leave blank to keep it" : undefined}
            aria-describedby={passwordHelpId}
          />
          <small id={passwordHelpId} className="field-help">
            {editing ? "Leave it blank to keep the saved password. " : ""}Nobody sees the password once it’s saved, not even you.
          </small>
        </label>
        {shown && <p role="alert" className="dialog-error">{shown}</p>}
        <div className="dialog-actions">
          <button type="button" className="secondary-button" onClick={onClose}>Cancel</button>
          <button className="primary-button" disabled={busy || (attempted && problem !== null)}>{busy && <LoaderCircle size={16} className="spin" />}{credential ? "Save" : "Add credential"}</button>
        </div>
      </form>
    </ModalDialog>
  );
}

// What a listing holds: the credentials, or "unreachable" when no role of
// the user's reaches the company (the server answers 404), which shows
// nothing.
type Listing = StoredCredential[] | "unreachable";

// The load of a section its user may not see: it never settles, and asks
// nothing of the server.
const skip = () => new Promise<Listing>(() => {});

// The "Credentials" section of a device's or company's page: what
// technicians can fill into password prompts there. A device lists its own,
// then its company's, which only the company's page changes.
export function CredentialsSection({ owner, companyName }: {
  owner: CredentialOwner;
  // The device's company, which its inherited credentials come from.
  companyName?: string | null;
}) {
  const confirmAction = useConfirmation();
  const { authorizedFetch, can } = useWorkspace();
  const titleId = useId();
  const canManage = can("credentials.manage");
  const visible = canManage || can("credentials.use");
  const load = useCallback(async (): Promise<Listing> => {
    try {
      return await fetchCredentials(authorizedFetch, owner);
    } catch (failure) {
      if (failure instanceof RequestError && failure.status === 404) return "unreachable";
      throw failure;
    }
  }, [authorizedFetch, owner]);
  const { data, error, reload, setData } = useResource(visible ? load : skip, "The credentials could not be loaded.");
  const [dialog, setDialog] = useState<{ credential: StoredCredential | null } | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const change = useCallback((update: (credentials: StoredCredential[]) => StoredCredential[]) => {
    setData((current) => (current === "unreachable" ? current : sortCredentials(update(current))));
  }, [setData]);

  if (!visible || data === "unreachable") return null;
  const credentials = data ?? [];

  const open = (credential: StoredCredential | null, button: HTMLElement) => {
    opener.current = button;
    setActionError(null);
    setDialog({ credential });
  };

  const remove = async (credential: StoredCredential) => {
    const where = owner.kind === "device" ? "this device" : "this company’s devices";
    if (!(await confirmAction("Delete credential", `Delete the credential “${credential.name}”? Technicians can no longer fill it on ${where}, and its password can’t be recovered.`))) return;
    setBusyId(credential.id);
    setActionError(null);
    try {
      await deleteCredential(authorizedFetch, credential.id);
      change((current) => current.filter((entry) => entry.id !== credential.id));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The credential could not be deleted."));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <section className="device-section" aria-labelledby={titleId}>
      <div className="section-heading">
        <h3 id={titleId}>Credentials</h3>
        {data && <button type="button" className="link-button" onClick={reload}>Refresh</button>}
        {data && canManage && (
          <button type="button" className="link-button" onClick={(event) => open(null, event.currentTarget)} aria-haspopup="dialog">
            <Plus size={14} aria-hidden="true" />Add
          </button>
        )}
      </div>
      <p className="field-help">
        Filled into sign-in, lock screen, UAC, macOS authorization and polkit password prompts from the viewer’s key menu during a remote session. Nobody sees a password once it’s saved.
      </p>
      {actionError && <p role="alert" className="dialog-error">{actionError}</p>}
      {!data ? (
        error
          ? <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
          : <p className="field-help" role="status"><LoaderCircle size={16} className="spin" /> Loading credentials…</p>
      ) : credentials.length === 0 ? (
        <p className="field-help">
          No credentials yet.{owner.kind === "device" && " A device is also offered its company’s."}
        </p>
      ) : (
        <dl className="detail-list">
          {credentials.map((credential) => {
            const own = credential.owner === owner.kind;
            return (
              <div key={credential.id} className="detail-row">
                <dt>{credential.name}</dt>
                <dd>
                  <div className="detail-value">
                    <code>{credential.username}</code>
                    {own && canManage && (
                      <>
                        <button type="button" className="link-button" onClick={(event) => open(credential, event.currentTarget)} aria-haspopup="dialog" aria-label={`Edit ${credential.name}`}>
                          <Pencil size={14} aria-hidden="true" />Edit
                        </button>
                        <button type="button" className="link-button" disabled={busyId === credential.id} onClick={() => void remove(credential)} aria-label={`Delete ${credential.name}`}>
                          {busyId === credential.id ? <LoaderCircle size={14} className="spin" aria-hidden="true" /> : <Trash2 size={14} aria-hidden="true" />}Delete
                        </button>
                      </>
                    )}
                  </div>
                  <div className="detail-meta">
                    {owner.kind === "device" && (credential.owner === "device"
                      ? <span className="meta-text">This device’s own</span>
                      : (
                        <span className="meta-text">
                          From {credential.company_id
                            ? <Link to={companyPath(credential.company_id)}>{companyName ?? "its company"}</Link>
                            : companyName ?? "its company"}
                          {canManage && "; change it on the company’s page"}
                        </span>
                      ))}
                    <Changed credential={credential} />
                  </div>
                </dd>
              </div>
            );
          })}
        </dl>
      )}
      {dialog && (
        <CredentialDialog
          owner={owner}
          credential={dialog.credential}
          existing={credentials}
          returnFocus={opener}
          onClose={() => setDialog(null)}
          onSaved={(saved) => change((current) => [...current.filter((entry) => entry.id !== saved.id), saved])}
        />
      )}
    </section>
  );
}
