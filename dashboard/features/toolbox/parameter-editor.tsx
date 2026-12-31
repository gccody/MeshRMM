import { ArrowDown, ArrowUp, Plus, Trash2 } from "lucide-react";
import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import type { ScriptLanguage } from "./model";
import {
  MAX_SCRIPT_PARAMETERS,
  PARAMETER_KIND_LABELS,
  type ParameterDraft,
  type ParameterKind,
  emptyParameterDraft,
  variableReference,
} from "./parameters";

type Props = {
  drafts: ParameterDraft[];
  onChange: (drafts: ParameterDraft[]) => void;
  /** How the hint spells reading a parameter. */
  language: ScriptLanguage;
};

/** Declares what a script asks for each time it runs. */
export function ParameterEditor({ drafts, onChange, language }: Props) {
  const update = (index: number, change: Partial<ParameterDraft>) =>
    onChange(drafts.map((draft, position) => (position === index ? { ...draft, ...change } : draft)));
  const move = (index: number, by: number) => {
    const moved = [...drafts];
    const [draft] = moved.splice(index, 1);
    moved.splice(index + by, 0, draft);
    onChange(moved);
  };
  return (
    <fieldset className="parameter-editor">
      <legend>Parameters</legend>
      <small className="field-help">
        Values asked for each time the script runs. The script reads each one from an environment variable, such as{" "}
        <code>{variableReference(language, drafts[0]?.name.trim() ?? "")}</code>.
      </small>
      {drafts.map((draft, index) => {
        const id = `parameter-${index}`;
        const name = draft.name.trim();
        return (
          <div key={index} className="parameter-card">
            <div className="form-row">
              <label htmlFor={`${id}-name`}>Name
                <input id={`${id}-name`} {...NOT_A_LOGIN_FIELD} value={draft.name} placeholder="target_folder" spellCheck={false} autoCapitalize="off" onChange={(event) => update(index, { name: event.target.value })} />
              </label>
              <label htmlFor={`${id}-label`}>Label (optional)
                <input id={`${id}-label`} {...NOT_A_LOGIN_FIELD} value={draft.label} placeholder={name || "Shown in forms"} onChange={(event) => update(index, { label: event.target.value })} />
              </label>
              <label htmlFor={`${id}-kind`}>Type
                <select id={`${id}-kind`} value={draft.kind} onChange={(event) => update(index, { kind: event.target.value as ParameterKind, default: "" })}>
                  {(Object.keys(PARAMETER_KIND_LABELS) as ParameterKind[]).map((kind) => <option key={kind} value={kind}>{PARAMETER_KIND_LABELS[kind]}</option>)}
                </select>
              </label>
            </div>
            {draft.kind === "choice" && (
              <label htmlFor={`${id}-options`}>Options, one per line
                <textarea id={`${id}-options`} {...NOT_A_LOGIN_FIELD} rows={3} value={draft.optionsText} onChange={(event) => update(index, { optionsText: event.target.value })} />
              </label>
            )}
            <div className="form-row">
              {draft.kind === "secret" ? (
                <small className="field-help">Secrets have no default, are never shown again, and are hidden in the run&apos;s output.</small>
              ) : draft.kind === "boolean" ? (
                <label htmlFor={`${id}-default`}>Default
                  <select id={`${id}-default`} value={draft.default} onChange={(event) => update(index, { default: event.target.value })}>
                    <option value="">None</option>
                    <option value="true">Yes</option>
                    <option value="false">No</option>
                  </select>
                </label>
              ) : (
                <label htmlFor={`${id}-default`}>Default (optional)
                  <input id={`${id}-default`} {...NOT_A_LOGIN_FIELD} value={draft.default} inputMode={draft.kind === "number" ? "decimal" : undefined} onChange={(event) => update(index, { default: event.target.value })} />
                </label>
              )}
              <label htmlFor={`${id}-description`}>Help (optional)
                <input id={`${id}-description`} {...NOT_A_LOGIN_FIELD} value={draft.description} onChange={(event) => update(index, { description: event.target.value })} />
              </label>
            </div>
            <div className="parameter-card-actions">
              <label className="parameter-required">
                <input type="checkbox" checked={draft.required} onChange={(event) => update(index, { required: event.target.checked })} />
                Required
              </label>
              <code className="parameter-variable">{variableReference(language, name)}</code>
              <span className="row-actions">
                <button type="button" className="icon-button" aria-label={`Move ${name || "parameter"} up`} disabled={index === 0} onClick={() => move(index, -1)}><ArrowUp size={15} /></button>
                <button type="button" className="icon-button" aria-label={`Move ${name || "parameter"} down`} disabled={index === drafts.length - 1} onClick={() => move(index, 1)}><ArrowDown size={15} /></button>
                <button type="button" className="icon-button" aria-label={`Remove ${name || "parameter"}`} onClick={() => onChange(drafts.filter((_, position) => position !== index))}><Trash2 size={15} /></button>
              </span>
            </div>
          </div>
        );
      })}
      <div>
        <button type="button" className="secondary-button" disabled={drafts.length >= MAX_SCRIPT_PARAMETERS} onClick={() => onChange([...drafts, emptyParameterDraft()])}>
          <Plus size={15} /> Add parameter
        </button>
      </div>
    </fieldset>
  );
}
