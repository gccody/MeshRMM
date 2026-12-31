import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { useConfirmation } from "../../lib/confirmation";
import { ArrowDown, ArrowUp, CircleAlert, KeySquare, LoaderCircle, Pencil, Plus, Trash2, X } from "lucide-react";
import { type FormEvent, type RefObject, useCallback, useId, useRef, useState } from "react";
import { AuthenticationRequired, RequestError, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useResource } from "../../lib/use-resource";
import { useCompanies, useTags } from "../agents/use-devices";
import { TagTargetFields } from "../tags/tag-chip";
import { HeaderActions } from "../workspace/header-actions";
import { useWorkspace } from "../workspace/workspace-context";
import { createPolicy, deletePolicy, fetchPolicies, reorderPolicies, updatePolicy } from "./local-admin-api";
import {
  CHARACTER_SETS,
  type CharacterSet,
  type LocalAdminPolicy,
  MAX_AFTER_REVEAL_HOURS,
  MAX_NAME_CHARS,
  MAX_PASSWORD_LENGTH,
  MAX_ROTATION_DAYS,
  MAX_UNIX_ACCOUNT_CHARS,
  MAX_WINDOWS_ACCOUNT_CHARS,
  MIN_PASSWORD_LENGTH,
  type PolicyDraft,
  accounts,
  coverage,
  everyText,
  moved,
  newPolicyDraft,
  policyDraft,
  policyInput,
  rotatesDevices,
} from "./model";

const SETS = Object.keys(CHARACTER_SETS) as CharacterSet[];

function PolicyDialog({ policy, returnFocus, onClose, onSaved }: {
  policy: LocalAdminPolicy | null;
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
  onSaved: (policy: LocalAdminPolicy) => void;
}) {
  const { authorizedFetch, inventory } = useWorkspace();
  const companies = useCompanies(inventory.devices);
  const tags = useTags(inventory.devices);
  const titleId = useId();
  const [draft, setDraft] = useState<PolicyDraft>(() => (policy ? policyDraft(policy) : newPolicyDraft(true)));
  const [attempted, setAttempted] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const checked = policyInput(draft);
  const problem = "problem" in checked ? checked.problem : null;
  const rotates = policy !== null && "input" in checked && rotatesDevices(policy, checked.input);
  const update = (change: Partial<PolicyDraft>) => {
    setDraft((current) => ({ ...current, ...change }));
    setError(null);
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setAttempted(true);
    if (!("input" in checked)) return;
    setBusy(true);
    try {
      const saved = policy ? await updatePolicy(authorizedFetch, policy.id, checked.input) : await createPolicy(authorizedFetch, checked.input);
      onSaved(saved);
      onClose();
    } catch (failure) {
      if (failure instanceof AuthenticationRequired) return;
      setError(failure instanceof RequestError && failure.code === "name_taken"
        ? `Another policy is called “${draft.name.trim()}”.`
        : errorText(failure, "The policy could not be saved."));
      setBusy(false);
    }
  };

  const shown = error ?? (attempted ? problem : null);
  return (
    <ModalDialog className="dialog role-modal" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{policy ? `Edit ${policy.name}` : "New local admin password policy"}</h2>
      <form onSubmit={(event) => void submit(event)} noValidate>
        <fieldset className="form-fields" disabled={busy}>
          <label>Name<input required maxLength={MAX_NAME_CHARS} value={draft.name} onChange={(event) => update({ name: event.target.value })} placeholder="Workstations" {...NOT_A_LOGIN_FIELD} /></label>
          <label className="checkbox-row"><input type="checkbox" checked={draft.enabled} onChange={(event) => update({ enabled: event.target.checked })} /> Enabled</label>
          <fieldset className="choice-list">
            <legend>Devices</legend>
            <label><input type="radio" name="laps-target" checked={draft.target === "all"} onChange={() => update({ target: "all" })} /><span><strong>Every device</strong>Including those enrolled later.</span></label>
            <label><input type="radio" name="laps-target" checked={draft.target === "companies"} disabled={!companies.length} onChange={() => update({ target: "companies" })} /><span><strong>Devices of chosen companies</strong>{companies.length ? "Choose them below." : "There are no companies yet."}</span></label>
            <label><input type="radio" name="laps-target" checked={draft.target === "tags"} disabled={!tags.length} onChange={() => update({ target: "tags" })} /><span><strong>Devices with chosen tags</strong>{tags.length ? "Whichever devices have them." : "There are no tags yet."}</span></label>
          </fieldset>
          {draft.target === "companies" && (
            <fieldset className="choice-list picker-list">
              <legend className="sr-only">Companies</legend>
              {companies.map((company) => (
                <label key={company.id}>
                  <input type="checkbox" checked={draft.companyIds.includes(company.id)} onChange={(event) => update({ companyIds: event.target.checked ? [...draft.companyIds, company.id] : draft.companyIds.filter((id) => id !== company.id) })} />
                  <strong>{company.name}</strong>
                </label>
              ))}
            </fieldset>
          )}
          {draft.target === "tags" && <TagTargetFields tags={tags} chosen={draft.tagIds} match={draft.tagMatch} onChange={({ tagIds, tagMatch }) => update({ ...(tagIds && { tagIds }), ...(tagMatch && { tagMatch }) })} />}
          <label>Windows account
            <input maxLength={MAX_WINDOWS_ACCOUNT_CHARS} value={draft.windowsAccount} onChange={(event) => update({ windowsAccount: event.target.value })} placeholder="The built-in Administrator" {...NOT_A_LOGIN_FIELD} spellCheck={false} autoCapitalize="off" />
            <small className="field-help">Leave it blank for the built-in Administrator, found whatever it has been renamed to.</small>
          </label>
          <label>macOS and Linux account
            <input maxLength={MAX_UNIX_ACCOUNT_CHARS} value={draft.unixAccount} onChange={(event) => update({ unixAccount: event.target.value })} placeholder="Not managed" {...NOT_A_LOGIN_FIELD} spellCheck={false} autoCapitalize="off" />
            <small className="field-help">Such as <code>meshadmin</code>. Leave it blank and this policy manages no account on its macOS and Linux devices. A macOS account with a secure token is refused: see the documentation.</small>
          </label>
          <label className="checkbox-row"><input type="checkbox" checked={draft.createAccount} onChange={(event) => update({ createAccount: event.target.checked })} /> Create the account if it’s missing, as an administrator</label>
          <label className="checkbox-row"><input type="checkbox" checked={draft.enableAccount} onChange={(event) => update({ enableAccount: event.target.checked })} /> Enable the account if it’s disabled</label>
          <small className="field-help">Off, a disabled account keeps its new password and stays disabled; Windows ships its built-in Administrator disabled.</small>
          <label>Password length
            <input type="number" inputMode="numeric" min={MIN_PASSWORD_LENGTH} max={MAX_PASSWORD_LENGTH} value={draft.passwordLength} onChange={(event) => update({ passwordLength: event.target.value })} />
          </label>
          <fieldset className="choice-list">
            <legend>Characters</legend>
            {SETS.map((set) => (
              <label key={set}>
                <input type="radio" name="laps-characters" checked={draft.characterSet === set} onChange={() => update({ characterSet: set })} />
                <span><strong>{CHARACTER_SETS[set].label}</strong>{CHARACTER_SETS[set].help}</span>
              </label>
            ))}
          </fieldset>
          <label>Rotate every (days)
            <input type="number" inputMode="numeric" min={1} max={MAX_ROTATION_DAYS} value={draft.rotationDays} onChange={(event) => update({ rotationDays: event.target.value })} />
          </label>
          <label>Rotate after a reveal (hours)
            <input type="number" inputMode="numeric" min={1} max={MAX_AFTER_REVEAL_HOURS} value={draft.afterRevealHours} onChange={(event) => update({ afterRevealHours: event.target.value })} placeholder="Don’t" />
            <small className="field-help">So a password someone saw, or a technician filled into a prompt, doesn’t stay in force. Leave it blank to rotate on schedule only.</small>
          </label>
        </fieldset>
        {rotates && <p className="field-help" role="status">Saving gives every device this policy covers a new password.</p>}
        {shown && <p role="alert" className="dialog-error">{shown}</p>}
        <div className="dialog-actions">
          <button type="button" className="secondary-button" onClick={onClose}>Cancel</button>
          <button className="primary-button" disabled={busy || (attempted && problem !== null)}>{busy && <LoaderCircle size={16} className="spin" />}{policy ? "Save" : "Add policy"}</button>
        </div>
      </form>
    </ModalDialog>
  );
}

// `/local-admin-passwords`: the policies that manage devices' local
// administrator passwords, in order. A device takes the first that covers it.
export function LocalAdminPoliciesPage() {
  const confirmAction = useConfirmation();
  const { authorizedFetch, can } = useWorkspace();
  const canManage = can("local_admin_passwords.manage");
  const load = useCallback(() => fetchPolicies(authorizedFetch), [authorizedFetch]);
  const { data, error, setData } = useResource(load, "The policies could not be loaded.");
  const [dialog, setDialog] = useState<{ policy: LocalAdminPolicy | null } | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const open = (policy: LocalAdminPolicy | null, button: HTMLElement) => {
    opener.current = button;
    setDialog({ policy });
  };

  const saved = (policy: LocalAdminPolicy) =>
    setData((current) => (current.some((entry) => entry.id === policy.id) ? current.map((entry) => (entry.id === policy.id ? policy : entry)) : [...current, policy]));

  const remove = async (policy: LocalAdminPolicy) => {
    if (!(await confirmAction("Delete policy", `Delete the policy “${policy.name}”? Its devices keep the passwords they have, which stay here to reveal, but nothing rotates them unless another policy covers them.`))) return;
    setBusyId(policy.id);
    setActionError(null);
    try {
      await deletePolicy(authorizedFetch, policy.id);
      setData((current) => current.filter((entry) => entry.id !== policy.id));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The policy could not be deleted."));
    } finally {
      setBusyId(null);
    }
  };

  const move = async (policy: LocalAdminPolicy, by: -1 | 1) => {
    if (!data) return;
    setBusyId(policy.id);
    setActionError(null);
    try {
      const policies = await reorderPolicies(authorizedFetch, moved(data, policy.id, by));
      setData(() => policies);
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The policies could not be reordered."));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <>
      {actionError && (
        <div className="error-banner" role="alert">
          <CircleAlert size={17} aria-hidden="true" /><span>{actionError}</span>
          <button onClick={() => setActionError(null)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      )}
      <HeaderActions>
        {canManage && <button type="button" className="primary-button" onClick={(event) => open(null, event.currentTarget)} aria-haspopup="dialog"><Plus size={16} /> New policy</button>}
      </HeaderActions>
      <section className="panel">
        <p className="field-help">
          The server sets a random password on each device’s local administrator account, keeps it encrypted, and rotates it. A device covered by several policies takes the first in this list; reveal or rotate its password on its page.
        </p>
        {!data ? (
          error
            ? <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
            : <p role="status" className="field-help"><LoaderCircle size={16} className="spin" /> Loading policies…</p>
        ) : data.length === 0 ? (
          <div className="empty-state">
            <KeySquare size={22} aria-hidden="true" />
            <strong>No policies yet</strong>
            <span>Add one to give every device it covers its own local administrator password, so one leaked password doesn’t open them all.</span>
          </div>
        ) : (
          <table className="data-table" aria-label="Local admin password policies">
            <thead><tr><th scope="col">Policy</th><th scope="col">Devices</th><th scope="col">Accounts</th><th scope="col">Rotation</th><th scope="col"><span className="sr-only">Actions</span></th></tr></thead>
            <tbody>
              {data.map((policy, index) => (
                <tr key={policy.id}>
                  <td>
                    <strong>{policy.name}</strong>
                    {!policy.enabled && <span className="badge badge-muted">Disabled</span>}
                    <span>{policy.password_length} characters · {CHARACTER_SETS[policy.character_set].label.toLowerCase()}</span>
                  </td>
                  <td>{coverage(policy)}</td>
                  <td>{accounts(policy)}{policy.create_account && <span>Created if missing</span>}</td>
                  <td>{everyText(policy.rotation_days)}{policy.rotate_after_reveal_hours !== null && <span>And {policy.rotate_after_reveal_hours} h after a reveal</span>}</td>
                  <td className="row-actions">
                    {canManage && <>
                      <button type="button" className="row-button" disabled={busyId !== null || index === 0} onClick={() => void move(policy, -1)} aria-label={`Move ${policy.name} up`} title="Move up"><ArrowUp size={16} /></button>
                      <button type="button" className="row-button" disabled={busyId !== null || index === data.length - 1} onClick={() => void move(policy, 1)} aria-label={`Move ${policy.name} down`} title="Move down"><ArrowDown size={16} /></button>
                      <button type="button" className="row-button" onClick={(event) => open(policy, event.currentTarget)} aria-haspopup="dialog" aria-label={`Edit ${policy.name}`} title="Edit policy"><Pencil size={16} /></button>
                      <button type="button" className="row-button danger" disabled={busyId === policy.id} onClick={() => void remove(policy)} aria-label={`Delete ${policy.name}`} title="Delete policy">{busyId === policy.id ? <LoaderCircle size={16} className="spin" /> : <Trash2 size={16} />}</button>
                    </>}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>
      {dialog && <PolicyDialog policy={dialog.policy} returnFocus={opener} onClose={() => setDialog(null)} onSaved={saved} />}
    </>
  );
}
