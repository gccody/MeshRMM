import { type ParameterValues, type ScriptParameter, parameterLabel } from "./parameters";
import { NOT_A_LOGIN_FIELD, NOT_A_LOGIN_PASSWORD } from "../../lib/autofill";

type Props = {
  /** The script's parameters, in order. */
  parameters: readonly ScriptParameter[];
  values: ParameterValues;
  onChange: (values: ParameterValues) => void;
  /** For a policy or alert rule, which keeps no secrets. */
  saved?: boolean;
  /** Makes the inputs' IDs unique on a page with several. */
  idPrefix: string;
  disabled?: boolean;
};

/** The values a run, job, policy or alert rule gives a script's parameters. */
export function ParameterInputs({ parameters, values, onChange, saved = false, idPrefix, disabled = false }: Props) {
  if (!parameters.length) return null;
  const set = (name: string, value: string) => onChange({ ...values, [name]: value });
  return (
    <fieldset className="parameter-inputs" disabled={disabled}>
      <legend>Parameters</legend>
      {parameters.map((parameter) => {
        const id = `${idPrefix}-parameter-${parameter.name}`;
        const value = values[parameter.name] ?? "";
        const label = parameterLabel(parameter);
        const fallback = parameter.default;
        const hint = parameter.kind === "secret" && saved
          ? "Saved automation doesn't keep secrets. Have the script read a secret custom field instead."
          : parameter.description;
        const title = <>{label}{parameter.required ? "" : " (optional)"}</>;
        let input;
        if (parameter.kind === "boolean" || parameter.kind === "choice") {
          const choices = parameter.kind === "boolean" ? [["true", "Yes"], ["false", "No"]] : (parameter.options ?? []).map((option) => [option, option]);
          const shown = (choice: string) => choices.find(([option]) => option === choice)?.[1] ?? choice;
          input = (
            <select id={id} value={value} onChange={(event) => set(parameter.name, event.target.value)}>
              <option value="">{fallback ? `Default: ${shown(fallback)}` : parameter.required ? "Choose…" : "No value"}</option>
              {choices.map(([option, text]) => <option key={option} value={option}>{text}</option>)}
            </select>
          );
        } else {
          input = (
            <input
              id={id}
              type={parameter.kind === "secret" ? "password" : "text"}
              inputMode={parameter.kind === "number" ? "decimal" : undefined}
              {...(parameter.kind === "secret" ? NOT_A_LOGIN_PASSWORD : NOT_A_LOGIN_FIELD)}
              value={value}
              placeholder={fallback ? `Default: ${fallback}` : undefined}
              disabled={parameter.kind === "secret" && saved}
              onChange={(event) => set(parameter.name, event.target.value)}
            />
          );
        }
        return (
          <label key={parameter.name} htmlFor={id}>
            {title}
            {input}
            {hint && <small className="field-help">{hint}</small>}
          </label>
        );
      })}
    </fieldset>
  );
}
