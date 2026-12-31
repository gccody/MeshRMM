import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { useConfirmation } from "../../lib/confirmation";
import { CircleAlert, LoaderCircle, Pencil, Plus, Trash2, WandSparkles, X } from "lucide-react";
import { type FormEvent, type RefObject, useCallback, useId, useRef, useState } from "react";
import { AuthenticationRequired, RequestError, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useResource } from "../../lib/use-resource";
import { PLATFORM_LABELS } from "../agents/types";
import { useCompanies, useTags } from "../agents/use-devices";
import { fetchLibrary } from "../applications/applications-api";
import { platformsOf } from "../applications/model";
import { coverage } from "../local-admin-passwords/model";
import { TagTargetFields } from "../tags/tag-chip";
import { LANGUAGE_LABELS, RUN_AS_LABELS, groupByFolder } from "../toolbox/model";
import { ParameterInputs } from "../toolbox/parameter-inputs";
import { fetchToolbox } from "../toolbox/toolbox-api";
import { useWorkspace } from "../workspace/workspace-context";
import { type ItemAction, type ItemDraft, MAX_ITEM_DESCRIPTION_CHARS, MAX_ITEM_NAME_CHARS, type SelfServiceItem, actionLabel, itemDraft, itemInput } from "./model";
import { deleteItem, fetchItems, saveItem } from "./tray-api";

const KIND_LABELS: Record<ItemAction["kind"], string> = { script: "Run a script", application: "Install an application" };

const byName = (items: SelfServiceItem[]) => items.sort((left, right) => left.name.localeCompare(right.name));

// The scripts and applications users may run from the tray by themselves.
export function SelfServiceSection() {
  const confirmAction = useConfirmation();
  const { authorizedFetch, can } = useWorkspace();
  const titleId = useId();
  const load = useCallback(() => fetchItems(authorizedFetch), [authorizedFetch]);
  const { data, error, setData } = useResource(load, "The self-service items could not be loaded.");
  const [dialog, setDialog] = useState<{ item: SelfServiceItem | null } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  // An item runs with its saver's access.
  const canSave = can("scripts.run") || can("applications.deploy");

  const open = (item: SelfServiceItem | null, button: HTMLElement) => {
    opener.current = button;
    setDialog({ item });
  };
  const remove = async (item: SelfServiceItem) => {
    if (!(await confirmAction("Delete item", `Delete “${item.name}”? Users can no longer run it from the tray.`))) return;
    setBusy(item.id);
    setActionError(null);
    try {
      await deleteItem(authorizedFetch, item.id);
      setData((current) => current.filter((candidate) => candidate.id !== item.id));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The item could not be deleted."));
    } finally {
      setBusy(null);
    }
  };

  return (
    <section className="device-section" aria-labelledby={titleId}>
      <div className="section-heading">
        <h2 id={titleId}>Self-service</h2>
        {canSave && <button type="button" className="primary-button" aria-haspopup="dialog" onClick={(event) => open(null, event.currentTarget)}><Plus size={16} /> New item</button>}
      </div>
      <p className="meta-text">Scripts and applications users run from the tray without asking anyone. The audit log records who ran what.</p>
      {actionError && <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{actionError}</p>}
      <div className="panel">
        {!data ? (
          error
            ? <p className="table-message form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
            : <p className="table-message" role="status"><LoaderCircle size={16} className="spin" /> Loading self-service items…</p>
        ) : data.length === 0 ? (
          <div className="empty-state">
            <WandSparkles size={22} aria-hidden="true" />
            <strong>No self-service items yet</strong>
            <span>Offer a script, such as one that clears the print queue, or an application users may install when they need it.</span>
          </div>
        ) : (
          <table className="data-table" aria-label="Self-service items">
            <thead><tr><th scope="col">Item</th><th scope="col">Does</th><th scope="col">Devices</th><th scope="col"><span className="sr-only">Actions</span></th></tr></thead>
            <tbody>
              {data.map((item) => (
                <tr key={item.id} className={item.enabled ? undefined : "row-disabled"}>
                  <td><strong>{item.name}</strong>{!item.enabled && <span className="badge badge-muted">Disabled</span>}{item.description && <span>{item.description}</span>}</td>
                  <td>{actionLabel(item)}<span>With {item.owner}’s access</span>{item.problem && <span className="form-error"><CircleAlert size={13} aria-hidden="true" /> Not offered: {item.problem}</span>}</td>
                  <td>{coverage(item)}</td>
                  <td className="row-actions">
                    {canSave && <button type="button" className="row-button" aria-haspopup="dialog" aria-label={`Edit ${item.name}`} title="Edit" onClick={(event) => open(item, event.currentTarget)}><Pencil size={16} /></button>}
                    <button type="button" className="row-button danger" disabled={busy !== null} aria-label={`Delete ${item.name}`} title="Delete" onClick={() => void remove(item)}>{busy === item.id ? <LoaderCircle size={16} className="spin" /> : <Trash2 size={16} />}</button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
      {dialog && <ItemDialog item={dialog.item} returnFocus={opener} onClose={() => setDialog(null)} onSaved={(saved) => {
        setData((current) => byName([...current.filter((candidate) => candidate.id !== saved.id), saved]));
        setDialog(null);
      }} />}
    </section>
  );
}

function ItemDialog({ item, returnFocus, onClose, onSaved }: {
  item: SelfServiceItem | null;
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
  onSaved: (item: SelfServiceItem) => void;
}) {
  const { authorizedFetch, can, inventory } = useWorkspace();
  const titleId = useId();
  const companies = useCompanies(inventory.devices);
  const tags = useTags(inventory.devices);
  const kinds = (["script", "application"] as const).filter((kind) => can(kind === "script" ? "scripts.run" : "applications.deploy"));
  const [draft, setDraft] = useState<ItemDraft>(() => itemDraft(item, kinds[0]));
  const [attempted, setAttempted] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(async () => {
    const [toolbox, applications] = await Promise.all([
      can("scripts.run") ? fetchToolbox(authorizedFetch) : null,
      can("applications.view") ? fetchLibrary(authorizedFetch) : null,
    ]);
    // The server offers users nothing but shared scripts.
    return { scripts: toolbox?.scripts.filter((script) => script.shared) ?? [], applications: applications ?? [] };
  }, [authorizedFetch, can]);
  const { data: choices, error: choicesError } = useResource(load, "The scripts and applications could not be loaded.");
  const script = choices?.scripts.find((candidate) => candidate.id === draft.scriptId);
  const checked = itemInput(draft, script);
  const problem = "problem" in checked ? checked.problem : null;
  const update = (change: Partial<ItemDraft>) => {
    setDraft((current) => ({ ...current, ...change }));
    setError(null);
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setAttempted(true);
    if (!("input" in checked)) return;
    setBusy(true);
    try {
      onSaved(await saveItem(authorizedFetch, item?.id ?? null, checked.input));
    } catch (failure) {
      if (failure instanceof AuthenticationRequired) return;
      setError(failure instanceof RequestError && failure.code === "name_taken"
        ? `Another item is called “${draft.name.trim()}”.`
        : errorText(failure, "The item could not be saved."));
      setBusy(false);
    }
  };

  const shown = error ?? (attempted ? problem : null) ?? choicesError;
  return (
    <ModalDialog className="dialog role-modal" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{item ? `Edit ${item.name}` : "New self-service item"}</h2>
      <p>It runs with your access: saving makes you its owner{item ? ` in place of ${item.owner}` : ""}, and it stops being offered when you lose the permission.</p>
      <form onSubmit={(event) => void submit(event)} noValidate>
        <fieldset className="form-fields" disabled={busy}>
          <label>Name<input required maxLength={MAX_ITEM_NAME_CHARS} value={draft.name} onChange={(event) => update({ name: event.target.value })} placeholder="Clear the print queue" {...NOT_A_LOGIN_FIELD} /><small className="field-help">What the tray’s menu says.</small></label>
          <label>Description (optional)<input maxLength={MAX_ITEM_DESCRIPTION_CHARS} value={draft.description} onChange={(event) => update({ description: event.target.value })} {...NOT_A_LOGIN_FIELD} /><small className="field-help">Shown to the user before it runs.</small></label>
          <label className="checkbox-row"><input type="checkbox" checked={draft.enabled} onChange={(event) => update({ enabled: event.target.checked })} /> Enabled</label>
          {kinds.length > 1 && (
            <div className="segmented" role="group" aria-label="What it does">
              {kinds.map((kind) => <button key={kind} type="button" aria-pressed={draft.kind === kind} onClick={() => update({ kind })}>{KIND_LABELS[kind]}</button>)}
            </div>
          )}
          {draft.kind === "script" ? <>
            <label>Script
              <select value={script ? draft.scriptId : ""} onChange={(event) => update({ scriptId: event.target.value, parameters: {} })}>
                <option value="" disabled>{!choices ? "Loading…" : choices.scripts.length ? "Choose a shared script" : "No shared scripts yet"}</option>
                {groupByFolder(choices?.scripts ?? []).map(({ folder, items }) => (
                  <optgroup key={folder} label={folder || "Top level"}>
                    {items.map((candidate) => <option key={candidate.id} value={candidate.id}>{candidate.name} ({LANGUAGE_LABELS[candidate.language]})</option>)}
                  </optgroup>
                ))}
              </select>
              <small className="field-help">Whoever may change the script changes what users run.</small>
            </label>
            <fieldset className="run-as-choice">
              <legend>Run as</legend>
              {(["user", "system"] as const).map((choice) => (
                <label key={choice}>
                  <input type="radio" name="self-service-run-as" checked={draft.runAs === choice} onChange={() => update({ runAs: choice })} />
                  <span><strong>{choice === "user" ? "The user who asks" : RUN_AS_LABELS.system}</strong>{choice === "user" ? "With their own rights only." : "SYSTEM on Windows, root on macOS and Linux. The script must not trust anything a user can change."}</span>
                </label>
              ))}
            </fieldset>
            {script && <ParameterInputs parameters={script.parameters ?? []} values={draft.parameters} onChange={(parameters) => update({ parameters })} idPrefix="self-service" saved />}
            {script && (script.parameters ?? []).length > 0 && <small className="field-help">Users can’t see or change these.</small>}
          </> : (
            <label>Application
              <select value={choices?.applications.some((candidate) => candidate.id === draft.applicationId) ? draft.applicationId : ""} onChange={(event) => update({ applicationId: event.target.value })}>
                <option value="" disabled>{!choices ? "Loading…" : choices.applications.length ? "Choose from the library" : "The library has no applications yet"}</option>
                {choices?.applications.map((candidate) => <option key={candidate.id} value={candidate.id}>{candidate.name} ({platformsOf(candidate).map((platform) => PLATFORM_LABELS[platform]).join(", ")})</option>)}
              </select>
              <small className="field-help">The Agent installs it for the whole device.</small>
            </label>
          )}
          <fieldset className="choice-list">
            <legend>Devices</legend>
            <label><input type="radio" name="self-service-target" checked={draft.target === "all"} onChange={() => update({ target: "all" })} /><span><strong>Every device</strong>That can run it.</span></label>
            <label><input type="radio" name="self-service-target" checked={draft.target === "companies"} disabled={!companies.length} onChange={() => update({ target: "companies" })} /><span><strong>Devices of chosen companies</strong>{companies.length ? "Choose them below." : "There are no companies yet."}</span></label>
            <label><input type="radio" name="self-service-target" checked={draft.target === "tags"} disabled={!tags.length} onChange={() => update({ target: "tags" })} /><span><strong>Devices with chosen tags</strong>{tags.length ? "Whichever devices have them." : "There are no tags yet."}</span></label>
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
        </fieldset>
        {shown && <p role="alert" className="dialog-error">{shown}</p>}
        <div className="dialog-actions">
          <button type="button" className="secondary-button" onClick={onClose}>Cancel</button>
          <button className="primary-button" disabled={busy || (attempted && problem !== null)}>{busy && <LoaderCircle size={16} className="spin" />}{item ? "Save" : "Add item"}</button>
        </div>
      </form>
    </ModalDialog>
  );
}
