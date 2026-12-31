import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { useConfirmation } from "../../lib/confirmation";
import { CircleAlert, LoaderCircle, Pencil, Plus, Trash2, X } from "lucide-react";
import { type FormEvent, type RefObject, useCallback, useId, useRef, useState } from "react";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useResource } from "../../lib/use-resource";
import { useCompanies } from "../agents/use-devices";
import { fetchChannels } from "../alerts/alerts-api";
import { useWorkspace } from "../workspace/workspace-context";
import { MAX_LINKS, MAX_LINK_LABEL_CHARS, type TrayLink, type TraySettings, type TraySettingsInput, settingsInput, settingsProblem, settingsSummary } from "./model";
import { fetchSettings, resetSettings, saveSettings } from "./tray-api";

// A company that is being given settings of its own starts from the default.
type Editing = { companyId: string | null; name: string | null; start: TraySettingsInput };

// What the tray shows: for every company, and for those with their own.
export function TraySettingsSection() {
  const confirmAction = useConfirmation();
  const { authorizedFetch, inventory } = useWorkspace();
  const titleId = useId();
  const companies = useCompanies(inventory.devices);
  const load = useCallback(() => fetchSettings(authorizedFetch), [authorizedFetch]);
  const { data, error, setData } = useResource(load, "The tray settings could not be loaded.");
  const [editing, setEditing] = useState<Editing | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const names = new Map(companies.map((company) => [company.id, company.name]));
  const nameOf = (settings: TraySettings) => settings.company_id === null ? "Every company" : names.get(settings.company_id) ?? "A company";
  const without = companies.filter((company) => !data?.some((settings) => settings.company_id === company.id));

  const open = (next: Editing, button: HTMLElement) => {
    opener.current = button;
    setEditing(next);
  };
  const reset = async (settings: TraySettings) => {
    const companyId = settings.company_id;
    if (!companyId || !(await confirmAction("Remove settings", `Remove ${nameOf(settings)}’s own settings? Its devices show what every company’s do again.`))) return;
    setBusy(companyId);
    setActionError(null);
    try {
      const saved = await resetSettings(authorizedFetch, companyId);
      setData(() => saved);
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The company’s settings could not be removed."));
    } finally {
      setBusy(null);
    }
  };

  return (
    <section className="device-section" aria-labelledby={titleId}>
      <div className="section-heading">
        <h2 id={titleId}>What the tray shows</h2>
        {data && without.length > 0 && (
          <select aria-label="Give a company its own settings" value="" onChange={(event) => {
            const company = companies.find((candidate) => candidate.id === event.target.value);
            if (company) open({ companyId: company.id, name: company.name, start: data[0] }, event.currentTarget);
          }}>
            <option value="">Give a company its own…</option>
            {without.map((company) => <option key={company.id} value={company.id}>{company.name}</option>)}
          </select>
        )}
      </div>
      <p className="meta-text">MeshRMM’s icon in the notification area or menu bar of each device, and the MeshRMM support application on Linux.</p>
      {actionError && <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{actionError}</p>}
      <div className="panel">
        {!data ? (
          error
            ? <p className="table-message form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
            : <p className="table-message" role="status"><LoaderCircle size={16} className="spin" /> Loading the settings…</p>
        ) : (
          <table className="data-table" aria-label="Tray settings">
            <thead><tr><th scope="col">Company</th><th scope="col">Shows</th><th scope="col"><span className="sr-only">Actions</span></th></tr></thead>
            <tbody>
              {data.map((settings) => (
                <tr key={settings.company_id ?? "default"}>
                  <td><strong>{nameOf(settings)}</strong>{settings.company_id === null && data.length > 1 && <span>Except those below</span>}</td>
                  <td>{settingsSummary(settings)}{settings.help_requests && <span>{settings.channel_ids.length ? `New requests notify ${settings.channel_ids.length} ${settings.channel_ids.length === 1 ? "channel" : "channels"}` : "New requests notify nobody"}</span>}</td>
                  <td className="row-actions">
                    <button type="button" className="row-button" aria-haspopup="dialog" aria-label={`Edit the settings of ${nameOf(settings)}`} title="Edit" onClick={(event) => open({ companyId: settings.company_id, name: settings.company_id === null ? null : nameOf(settings), start: settings }, event.currentTarget)}><Pencil size={16} /></button>
                    {settings.company_id !== null && <button type="button" className="row-button danger" disabled={busy !== null} aria-label={`Remove the settings of ${nameOf(settings)}`} title="Use every company’s" onClick={() => void reset(settings)}>{busy === settings.company_id ? <LoaderCircle size={16} className="spin" /> : <Trash2 size={16} />}</button>}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
      {editing && <SettingsDialog editing={editing} returnFocus={opener} onClose={() => setEditing(null)} onSaved={(saved) => { setData(() => saved); setEditing(null); }} />}
    </section>
  );
}

function SettingsDialog({ editing, returnFocus, onClose, onSaved }: {
  editing: Editing;
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
  onSaved: (settings: TraySettings[]) => void;
}) {
  const { authorizedFetch, can } = useWorkspace();
  const titleId = useId();
  const [draft, setDraft] = useState<TraySettingsInput>(() => settingsInput(editing.start));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [attempted, setAttempted] = useState(false);
  const seesChannels = can("alerts.manage");
  const loadChannels = useCallback(async () => (seesChannels ? (await fetchChannels(authorizedFetch)).channels : []), [authorizedFetch, seesChannels]);
  const { data: channels, error: channelsError } = useResource(loadChannels, "The notification channels could not be loaded.");
  const problem = settingsProblem(draft);
  const update = (change: Partial<TraySettingsInput>) => {
    setDraft((current) => ({ ...current, ...change }));
    setError(null);
  };
  const setLink = (index: number, change: Partial<TrayLink>) => update({ links: draft.links.map((link, at) => (at === index ? { ...link, ...change } : link)) });

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setAttempted(true);
    if (problem) return;
    setBusy(true);
    try {
      onSaved(await saveSettings(authorizedFetch, editing.companyId, settingsInput(draft)));
    } catch (failure) {
      if (failure instanceof AuthenticationRequired) return;
      setError(errorText(failure, "The tray settings could not be saved."));
      setBusy(false);
    }
  };

  const shown = error ?? (attempted ? problem : null);
  return (
    <ModalDialog className="dialog role-modal" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{editing.name ? `The tray at ${editing.name}` : "The tray at every company"}</h2>
      <p>{editing.name ? "These replace what every company’s devices show." : "A company can have its own instead."} The menu also lists the self-service items its device has.</p>
      <form onSubmit={(event) => void submit(event)} noValidate>
        <fieldset className="form-fields" disabled={busy}>
          <label className="checkbox-row"><input type="checkbox" checked={draft.help_requests} onChange={(event) => update({ help_requests: event.target.checked })} /><span><strong>Request help</strong>Users write what they need, and it waits on the Help requests page.</span></label>
          <label className="checkbox-row"><input type="checkbox" checked={draft.screenshots} disabled={!draft.help_requests} onChange={(event) => update({ screenshots: event.target.checked })} /><span><strong>Offer a screenshot with it</strong>They see it before they send it and can leave it out.</span></label>
          <label className="checkbox-row"><input type="checkbox" checked={draft.show_device} onChange={(event) => update({ show_device: event.target.checked })} /><span><strong>The device’s name and address</strong>To read out on the phone.</span></label>
          <fieldset className="tray-links">
            <legend>Links</legend>
            {draft.links.map((link, index) => (
              <div key={index} className="tray-link">
                <input {...NOT_A_LOGIN_FIELD} aria-label={`Name of link ${index + 1}`} maxLength={MAX_LINK_LABEL_CHARS} value={link.label} placeholder="Help desk" onChange={(event) => setLink(index, { label: event.target.value })} />
                <input aria-label={`Address of link ${index + 1}`} type="url" {...NOT_A_LOGIN_FIELD} value={link.url} placeholder="https://help.example.com" spellCheck={false} onChange={(event) => setLink(index, { url: event.target.value })} />
                <button type="button" className="row-button danger" aria-label={`Remove link ${index + 1}`} title="Remove" onClick={() => update({ links: draft.links.filter((_, at) => at !== index) })}><Trash2 size={16} /></button>
              </div>
            ))}
            {draft.links.length < MAX_LINKS && <button type="button" className="secondary-button" onClick={() => update({ links: [...draft.links, { label: "", url: "" }] })}><Plus size={15} /> Add a link</button>}
            <small className="field-help">Web pages, mailto: and tel: addresses. They open as the user.</small>
          </fieldset>
          <fieldset className="choice-list picker-list">
            <legend>Tell these channels of new requests</legend>
            {!seesChannels && <p className="field-help">You can’t see notification channels. {draft.channel_ids.length ? "The chosen ones stay." : "Someone with the alerts.manage permission can choose them."}</p>}
            {channelsError && <p className="dialog-error" role="alert">{channelsError}</p>}
            {seesChannels && channels?.length === 0 && <p className="field-help">There are no channels yet. Add them on the Notification channels page.</p>}
            {channels?.map((channel) => (
              <label key={channel.id}>
                <input type="checkbox" checked={draft.channel_ids.includes(channel.id)} onChange={(event) => update({ channel_ids: event.target.checked ? [...draft.channel_ids, channel.id] : draft.channel_ids.filter((id) => id !== channel.id) })} />
                <strong>{channel.name}</strong>
              </label>
            ))}
          </fieldset>
        </fieldset>
        {shown && <p role="alert" className="dialog-error">{shown}</p>}
        <div className="dialog-actions">
          <button type="button" className="secondary-button" onClick={onClose}>Cancel</button>
          <button className="primary-button" disabled={busy || (attempted && problem !== null)}>{busy && <LoaderCircle size={16} className="spin" />}Save</button>
        </div>
      </form>
    </ModalDialog>
  );
}
