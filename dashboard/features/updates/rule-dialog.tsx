import "./updates.css";
import { LoaderCircle, X } from "lucide-react";
import { type FormEvent, type RefObject, useId, useState } from "react";
import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useCompanies, useTags } from "../agents/use-devices";
import { TagTargetFields } from "../tags/tag-chip";
import { useWorkspace } from "../workspace/workspace-context";
import {
  ACTION_HELP,
  ACTION_LABELS,
  MATCH_HELP,
  MATCH_LABELS,
  MAX_NOTE_CHARS,
  MAX_PATTERN_CHARS,
  type RuleAction,
  type RuleDraft,
  type RuleMatch,
  type UpdateRule,
  ruleInput,
  ruleSubject,
} from "./rules";
import { createRule, updateRule } from "./updates-api";

const ACTIONS = Object.keys(ACTION_LABELS) as RuleAction[];
const MATCHES = Object.keys(MATCH_LABELS) as RuleMatch[];
const PLACEHOLDERS: Record<RuleMatch, string> = { kb: "KB5034441", package: "openssl", update: "macOS Tahoe 26.2" };

// Blocks an update, or approves one early, or edits the rule that does.
// `initial` fills the form, such as from a device's pending update.
export function RuleDialog({ rule, initial, returnFocus, onClose, onSaved }: {
  rule: UpdateRule | null;
  initial: RuleDraft;
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
  onSaved: (rule: UpdateRule) => void;
}) {
  const { authorizedFetch, inventory } = useWorkspace();
  const companies = useCompanies(inventory.devices);
  const tags = useTags(inventory.devices);
  const titleId = useId();
  const [draft, setDraft] = useState(initial);
  const [attempted, setAttempted] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const checked = ruleInput(draft);
  const problem = "problem" in checked ? checked.problem : null;
  const update = (change: Partial<RuleDraft>) => {
    setDraft((current) => ({ ...current, ...change }));
    setError(null);
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setAttempted(true);
    if (!("input" in checked)) return;
    setBusy(true);
    try {
      onSaved(rule ? await updateRule(authorizedFetch, rule.id, checked.input) : await createRule(authorizedFetch, checked.input));
      onClose();
    } catch (failure) {
      if (failure instanceof AuthenticationRequired) return;
      setError(errorText(failure, "The rule could not be saved."));
      setBusy(false);
    }
  };

  const shown = error ?? (attempted ? problem : null);
  return (
    <ModalDialog className="dialog role-modal" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{rule ? `Edit the rule for ${ruleSubject(rule)}` : "Block or approve an update"}</h2>
      <form onSubmit={(event) => void submit(event)} noValidate>
        <fieldset className="form-fields" disabled={busy}>
          <fieldset className="choice-list">
            <legend>What to do</legend>
            {ACTIONS.map((action) => (
              <label key={action}>
                <input type="radio" name="rule-action" checked={draft.action === action} onChange={() => update({ action })} />
                <span><strong>{ACTION_LABELS[action]}</strong>{ACTION_HELP[action]}</span>
              </label>
            ))}
          </fieldset>
          <label htmlFor="rule-match">Which update
            <select id="rule-match" value={draft.match} onChange={(event) => update({ match: event.target.value as RuleMatch })}>
              {MATCHES.map((match) => <option key={match} value={match}>{MATCH_LABELS[match]}</option>)}
            </select>
          </label>
          <label>{draft.match === "kb" ? "KB number" : draft.match === "package" ? "Package" : "Title or ID"}
            <input required maxLength={MAX_PATTERN_CHARS} value={draft.pattern} onChange={(event) => update({ pattern: event.target.value })} placeholder={PLACEHOLDERS[draft.match]} {...NOT_A_LOGIN_FIELD} spellCheck={false} autoCapitalize="off" />
            <small className="field-help">{MATCH_HELP[draft.match]}</small>
          </label>
          {draft.match === "package" && (
            <label>Version
              <input maxLength={MAX_PATTERN_CHARS} value={draft.version} onChange={(event) => update({ version: event.target.value })} placeholder="Every version" {...NOT_A_LOGIN_FIELD} spellCheck={false} autoCapitalize="off" />
              <small className="field-help">As the package manager writes it. With a version, a later fix still installs; leave it blank for every version.</small>
            </label>
          )}
          <label>Note
            <textarea {...NOT_A_LOGIN_FIELD} rows={2} maxLength={MAX_NOTE_CHARS} value={draft.note} onChange={(event) => update({ note: event.target.value })} placeholder={draft.action === "block" ? "Breaks printing; waiting for a fix" : "Fixes the VPN outage"} />
            <small className="field-help">Why, for whoever sees the update on a device.</small>
          </label>
          <fieldset className="choice-list">
            <legend>Devices</legend>
            <label><input type="radio" name="rule-target" checked={draft.target === "all"} onChange={() => update({ target: "all" })} /><span><strong>Every device</strong>Including those enrolled later.</span></label>
            <label><input type="radio" name="rule-target" checked={draft.target === "companies"} disabled={!companies.length && draft.target !== "companies"} onChange={() => update({ target: "companies" })} /><span><strong>Devices of chosen companies</strong>{companies.length ? "Choose them below." : "There are no companies yet."}</span></label>
            <label><input type="radio" name="rule-target" checked={draft.target === "tags"} disabled={!tags.length && draft.target !== "tags"} onChange={() => update({ target: "tags" })} /><span><strong>Devices with chosen tags</strong>{tags.length ? "Whichever devices have them." : "There are no tags yet."}</span></label>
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
          <button className="primary-button" disabled={busy || (attempted && problem !== null)}>{busy && <LoaderCircle size={16} className="spin" />}{rule ? "Save" : draft.action === "block" ? "Block update" : "Approve update"}</button>
        </div>
      </form>
    </ModalDialog>
  );
}
