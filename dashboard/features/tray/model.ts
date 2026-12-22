// What devices' trays show: settings per company with a default, and the
// self-service items, as the server sends them. The rules mirror the
// server's (crates/protocol-types/src/support.rs), so forms can explain a
// problem before saving. See docs/request-help.md. Imports carry the .ts
// extension so node:test can load this module directly.
import type { TagMatch } from "../tags/model.ts";
import { type RunAs, type ToolboxScript, RUN_AS_LABELS } from "../toolbox/model.ts";
import { type ParameterValues, parameterValuesBody, parameterValuesProblem } from "../toolbox/parameters.ts";

export type TrayLink = { label: string; url: string };

export type TraySettingsInput = {
  help_requests: boolean;
  screenshots: boolean;
  show_device: boolean;
  links: TrayLink[];
  // The notification channels that hear of a new help request.
  channel_ids: string[];
};

// `company_id` is null for the default, which comes first.
export type TraySettings = TraySettingsInput & { company_id: string | null; updated_at: number };

export type ItemAction =
  | { kind: "script"; script_id: string; run_as: RunAs; parameters: ParameterValues }
  | { kind: "application"; application_id: string };

export type ItemTarget = "all" | "companies" | "tags";

export type SelfServiceItem = {
  id: string;
  name: string;
  description: string;
  enabled: boolean;
  action: ItemAction;
  // Null once the script or application is gone.
  action_name: string | null;
  target: ItemTarget;
  company_ids: string[];
  tag_ids: string[];
  tag_match: TagMatch;
  target_names: string | null;
  // Whose access it runs with: whoever saved it last.
  owner: string;
  // Why no device is offered it, if none is although it is enabled.
  problem: string | null;
};

export const MAX_LINKS = 10;
export const MAX_LINK_LABEL_CHARS = 60;
export const MAX_LINK_URL_BYTES = 2_000;
export const MAX_ITEM_NAME_CHARS = 60;
export const MAX_ITEM_DESCRIPTION_CHARS = 300;

// eslint-disable-next-line no-control-regex
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/u;
const isLabel = (text: string, longest: number) => text !== "" && Array.from(text).length <= longest && !CONTROL.test(text);

// A web page, an email address or a phone number, and nothing else: another
// scheme could start a program on the device.
export const isTrayUrl = (url: string) =>
  url.length <= MAX_LINK_URL_BYTES
  && (/^https?:\/\/[A-Za-z0-9\-._~:@!$&'()*+,;=%[\]][A-Za-z0-9\-._~:/?#[\]@!$&'()*+,;=%]*$/iu.test(url)
    || /^(?:mailto|tel):[A-Za-z0-9\-._~:?#[\]@!$&'()*+,;=%][A-Za-z0-9\-._~:/?#[\]@!$&'()*+,;=%]*$/iu.test(url));

export function settingsProblem(settings: Pick<TraySettingsInput, "links">): string | null {
  if (settings.links.length > MAX_LINKS) return `The tray shows up to ${MAX_LINKS} links.`;
  for (const link of settings.links) {
    const label = link.label.trim();
    if (!isLabel(label, MAX_LINK_LABEL_CHARS)) return `Give each link a name of up to ${MAX_LINK_LABEL_CHARS} characters.`;
    if (!isTrayUrl(link.url.trim())) return `“${label}” needs an address that starts with https://, http://, mailto: or tel:.`;
  }
  return null;
}

export const settingsInput = (settings: TraySettingsInput): TraySettingsInput => ({
  help_requests: settings.help_requests,
  screenshots: settings.screenshots,
  show_device: settings.show_device,
  links: settings.links.map((link) => ({ label: link.label.trim(), url: link.url.trim() })),
  channel_ids: [...settings.channel_ids],
});

// What a company's tray shows, in words.
export function settingsSummary(settings: TraySettingsInput) {
  const parts = [
    settings.help_requests ? (settings.screenshots ? "Request help, with a screenshot" : "Request help, without screenshots") : "",
    settings.show_device ? "the device’s name and address" : "",
    settings.links.length ? `${settings.links.length} ${settings.links.length === 1 ? "link" : "links"}` : "",
  ].filter(Boolean);
  if (!parts.length) return "Only self-service items";
  const text = parts.join(", ");
  return text.charAt(0).toUpperCase() + text.slice(1);
}

// What the item editor holds.
export type ItemDraft = {
  name: string;
  description: string;
  enabled: boolean;
  kind: ItemAction["kind"];
  scriptId: string;
  runAs: RunAs;
  parameters: ParameterValues;
  applicationId: string;
  target: ItemTarget;
  companyIds: string[];
  tagIds: string[];
  tagMatch: TagMatch;
};

export function itemDraft(item: SelfServiceItem | null, kind: ItemAction["kind"] = "script"): ItemDraft {
  const script = item?.action.kind === "script" ? item.action : null;
  return {
    name: item?.name ?? "",
    description: item?.description ?? "",
    enabled: item?.enabled ?? true,
    kind: item?.action.kind ?? kind,
    scriptId: script?.script_id ?? "",
    runAs: script?.run_as ?? "user",
    parameters: script?.parameters ?? {},
    applicationId: item?.action.kind === "application" ? item.action.application_id : "",
    target: item?.target ?? "all",
    companyIds: item?.company_ids ?? [],
    tagIds: item?.tag_ids ?? [],
    tagMatch: item?.tag_match ?? "any",
  };
}

// The draft as the server takes it, or why it can't be saved. `script` is
// the chosen one, once the toolbox is known.
export function itemInput(draft: ItemDraft, script: Pick<ToolboxScript, "parameters"> | undefined): { input: unknown } | { problem: string } {
  const name = draft.name.trim();
  if (!name) return { problem: "Name the item." };
  if (!isLabel(name, MAX_ITEM_NAME_CHARS)) return { problem: `The name is one line of up to ${MAX_ITEM_NAME_CHARS} characters.` };
  const description = draft.description.trim();
  if (description && !isLabel(description, MAX_ITEM_DESCRIPTION_CHARS)) return { problem: `The description is one line of up to ${MAX_ITEM_DESCRIPTION_CHARS} characters.` };
  let action: ItemAction;
  if (draft.kind === "script") {
    if (!script) return { problem: "Choose a script." };
    const problem = parameterValuesProblem(script.parameters ?? [], draft.parameters, true);
    if (problem) return { problem };
    action = { kind: "script", script_id: draft.scriptId, run_as: draft.runAs, parameters: parameterValuesBody(script.parameters ?? [], draft.parameters, true) };
  } else {
    if (!draft.applicationId) return { problem: "Choose an application." };
    action = { kind: "application", application_id: draft.applicationId };
  }
  if (draft.target === "companies" && !draft.companyIds.length) return { problem: "Choose at least one company, or every device." };
  if (draft.target === "tags" && !draft.tagIds.length) return { problem: "Choose at least one tag, or every device." };
  return {
    input: {
      name,
      description,
      enabled: draft.enabled,
      action,
      target: draft.target,
      company_ids: draft.target === "companies" ? draft.companyIds : [],
      tag_ids: draft.target === "tags" ? draft.tagIds : [],
      tag_match: draft.tagMatch,
    },
  };
}

// What an item does, in words.
export function actionLabel(item: Pick<SelfServiceItem, "action" | "action_name">) {
  if (item.action.kind === "application") return `Installs ${item.action_name ?? "a deleted application"}`;
  return `Runs ${item.action_name ?? "a deleted script"} as the ${RUN_AS_LABELS[item.action.run_as].toLowerCase()}`;
}
