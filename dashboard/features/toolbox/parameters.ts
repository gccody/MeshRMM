// Script parameters: what a script asks for each time it runs, and the
// values a run, job, policy or alert rule gives. The rules mirror the
// server's (crates/protocol-types/src/script_parameters.rs), so forms can
// explain a problem before saving. See docs/toolbox.md#parameters.

import type { ScriptLanguage } from "./model.ts";

export type ParameterKind = "text" | "number" | "boolean" | "choice" | "secret";

export type ScriptParameter = {
  /** Read by the script as `MESHRMM_PARAM_<NAME>`. */
  name: string;
  /** What forms call it; the name when empty. */
  label?: string;
  kind: ParameterKind;
  /** A choice's options. */
  options?: string[];
  default?: string;
  required: boolean;
  description?: string;
};

/** Values by parameter name. An empty value is no value. */
export type ParameterValues = Record<string, string>;

/** A parameter as the script editor holds it: options one per line. */
export type ParameterDraft = {
  name: string;
  label: string;
  kind: ParameterKind;
  optionsText: string;
  default: string;
  required: boolean;
  description: string;
};

export const MAX_SCRIPT_PARAMETERS = 20;
export const MAX_PARAMETER_LABEL_CHARS = 80;
export const MAX_PARAMETER_DESCRIPTION_BYTES = 500;
export const MAX_PARAMETER_OPTIONS = 50;
export const MAX_PARAMETER_OPTION_CHARS = 120;
export const MAX_PARAMETER_VALUE_BYTES = 1024;

export const PARAMETER_KIND_LABELS: Record<ParameterKind, string> = {
  text: "Text",
  number: "Number",
  boolean: "Yes or no",
  choice: "Choice",
  secret: "Secret",
};

const NAME = /^[a-z][a-z0-9_]{0,63}$/u;
const NUMBER = /^[+-]?(?:\d+\.?\d*|\.\d+)$/u;
// eslint-disable-next-line no-control-regex
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/u;
const encoder = new TextEncoder();
const bytes = (text: string) => encoder.encode(text).length;
const characters = (text: string) => Array.from(text).length;

/** The environment variable a script reads the parameter `name` from. */
export const parameterVariable = (name: string) => `MESHRMM_PARAM_${name.toUpperCase()}`;

/** How a script in `language` reads the parameter `name`. */
export function variableReference(language: ScriptLanguage, name: string) {
  const variable = parameterVariable(name || "name");
  switch (language) {
    case "powershell": return `$env:${variable}`;
    case "cmd": return `%${variable}%`;
    case "shell": return `"$${variable}"`;
  }
}

/** What people see a parameter called. */
export const parameterLabel = (parameter: Pick<ScriptParameter, "name" | "label">) => parameter.label?.trim() || parameter.name;

export const emptyParameterDraft = (): ParameterDraft => ({
  name: "",
  label: "",
  kind: "text",
  optionsText: "",
  default: "",
  required: false,
  description: "",
});

export const parameterDraft = (parameter: ScriptParameter): ParameterDraft => ({
  name: parameter.name,
  label: parameter.label ?? "",
  kind: parameter.kind,
  optionsText: (parameter.options ?? []).join("\n"),
  default: parameter.default ?? "",
  required: parameter.required,
  description: parameter.description ?? "",
});

const options = (draft: ParameterDraft) => draft.optionsText.split("\n").map((option) => option.trim()).filter(Boolean);

/** The parameter a draft saves as. */
export function parameterFromDraft(draft: ParameterDraft): ScriptParameter {
  const parameter: ScriptParameter = { name: draft.name.trim(), kind: draft.kind, required: draft.required };
  const label = draft.label.trim();
  if (label) parameter.label = label;
  if (draft.kind === "choice") parameter.options = options(draft);
  const fallback = draft.default.trim();
  if (fallback && draft.kind !== "secret") parameter.default = fallback;
  const description = draft.description.trim();
  if (description) parameter.description = description;
  return parameter;
}

/** Why `value` doesn't suit `parameter`, or `null` when it does. */
export function valueProblem(parameter: ScriptParameter, value: string): string | null {
  const label = `\u201c${parameterLabel(parameter)}\u201d`;
  if (bytes(value) > MAX_PARAMETER_VALUE_BYTES) return `${label} can be up to ${MAX_PARAMETER_VALUE_BYTES} bytes.`;
  if (CONTROL.test(value)) return `${label} is one line of text.`;
  switch (parameter.kind) {
    case "number": return NUMBER.test(value) ? null : `${label} is a number, such as 30 or 2.5.`;
    case "boolean": return value === "true" || value === "false" ? null : `${label} is yes or no.`;
    case "choice": return parameter.options?.includes(value) ? null : `Choose one of the options for ${label}.`;
    default: return null;
  }
}

/** Why the script's parameters can't be saved, or `null` when they can. */
export function parameterDraftsProblem(drafts: readonly ParameterDraft[]): string | null {
  if (drafts.length > MAX_SCRIPT_PARAMETERS) return `A script can have up to ${MAX_SCRIPT_PARAMETERS} parameters.`;
  const seen = new Set<string>();
  for (const draft of drafts) {
    const name = draft.name.trim();
    if (!NAME.test(name)) {
      return `Parameter names start with a lowercase letter, then up to 63 lowercase letters, digits and underscores${name ? `: \u201c${name}\u201d doesn't` : ""}.`;
    }
    if (seen.has(name)) return `Two parameters are named \u201c${name}\u201d.`;
    seen.add(name);
    const label = draft.label.trim();
    if (characters(label) > MAX_PARAMETER_LABEL_CHARS || CONTROL.test(label)) {
      return `The label of \u201c${name}\u201d is one line of up to ${MAX_PARAMETER_LABEL_CHARS} characters.`;
    }
    if (bytes(draft.description.trim()) > MAX_PARAMETER_DESCRIPTION_BYTES) {
      return `Shorten the description of \u201c${name}\u201d to ${MAX_PARAMETER_DESCRIPTION_BYTES} bytes.`;
    }
    if (draft.kind === "choice") {
      const choices = options(draft);
      if (!choices.length || choices.length > MAX_PARAMETER_OPTIONS) return `Give \u201c${name}\u201d 1 to ${MAX_PARAMETER_OPTIONS} options, one per line.`;
      if (choices.some((option) => characters(option) > MAX_PARAMETER_OPTION_CHARS)) return `Options of \u201c${name}\u201d can be up to ${MAX_PARAMETER_OPTION_CHARS} characters.`;
      if (new Set(choices).size !== choices.length) return `\u201c${name}\u201d offers an option twice.`;
    }
    const fallback = draft.default.trim();
    if (fallback && draft.kind !== "secret") {
      const problem = valueProblem(parameterFromDraft(draft), fallback);
      if (problem) return `The default of ${problem.charAt(0).toLowerCase()}${problem.slice(1)}`;
    }
  }
  return null;
}

/** The value a run uses: its own, or else the default. */
const effectiveValue = (parameter: ScriptParameter, values: ParameterValues) => values[parameter.name]?.trim() || parameter.default || "";

/**
 * Why a run, job, policy or rule with `values` can't run the script, or
 * `null` when it can. `saved` is for policies and rules, which keep no
 * secrets.
 */
export function parameterValuesProblem(parameters: readonly ScriptParameter[], values: ParameterValues, saved = false): string | null {
  for (const parameter of parameters) {
    const label = `\u201c${parameterLabel(parameter)}\u201d`;
    if (saved && parameter.kind === "secret") {
      if (parameter.required) return `The script needs the secret ${label}, which saved automation can't keep. Have the script read a secret custom field instead.`;
      continue;
    }
    const value = effectiveValue(parameter, values);
    if (!value) {
      if (parameter.required) return `Give a value for ${label}.`;
      continue;
    }
    const problem = valueProblem(parameter, value);
    if (problem) return problem;
  }
  return null;
}

/**
 * The values to send for `parameters`: trimmed, without empty ones, without
 * values for parameters the script doesn't have, and without secrets when
 * `saved`.
 */
export function parameterValuesBody(parameters: readonly ScriptParameter[], values: ParameterValues, saved = false): ParameterValues {
  const body: ParameterValues = {};
  for (const parameter of parameters) {
    if (saved && parameter.kind === "secret") continue;
    const value = values[parameter.name]?.trim();
    if (value) body[parameter.name] = value;
  }
  return body;
}
