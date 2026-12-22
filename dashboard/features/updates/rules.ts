// Update rules as the server sends them: updates that are blocked, and those
// approved early for policies that wait. See docs/patch-management.md.
// Imports carry the .ts extension so node:test can load this module directly.
import type { TagMatch } from "../tags/model.ts";
import type { PendingUpdate, UpdateManager } from "./model.ts";

export type RuleAction = "block" | "approve";
export type RuleMatch = "kb" | "package" | "update";
export type RuleTarget = "all" | "companies" | "tags";

// GET /v1/update-rules
export type UpdateRule = {
  id: string;
  action: RuleAction;
  match: RuleMatch;
  pattern: string;
  // A package's version; null for every one.
  version: string | null;
  note: string;
  target: RuleTarget;
  company_ids: string[];
  tag_ids: string[];
  tag_match: TagMatch;
  // The companies' or tags' names in words; null for every device.
  target_names: string | null;
  created_at: number;
  updated_at: number;
  // Who last saved it; null once they are removed.
  updated_by: string | null;
};

export type RuleInput = {
  action: RuleAction;
  match: RuleMatch;
  pattern: string;
  version: string | null;
  note: string;
  target: RuleTarget;
  company_ids: string[];
  tag_ids: string[];
  tag_match: TagMatch;
};

export const MAX_NOTE_CHARS = 500;
export const MAX_PATTERN_CHARS = 200;

export const ACTION_LABELS: Record<RuleAction, string> = { block: "Block", approve: "Approve early" };
export const ACTION_HELP: Record<RuleAction, string> = {
  block: "Never installed on the devices below, unless a technician installs it anyway.",
  approve: "Policies that wait for updates to be out for a while install it at once.",
};

export const MATCH_LABELS: Record<RuleMatch, string> = {
  kb: "Windows KB number",
  package: "Linux package",
  update: "Update by title",
};
export const MATCH_HELP: Record<RuleMatch, string> = {
  kb: "Such as KB5034441.",
  package: "By name without its architecture, such as openssl. * stands for any text, as in linux-image-*.",
  update: "Any system’s update by its whole title, or its ID, such as macOS Tahoe 26.2. * stands for any text, as in *Firmware*.",
};

export type RuleDraft = {
  action: RuleAction;
  match: RuleMatch;
  pattern: string;
  version: string;
  note: string;
  target: RuleTarget;
  companyIds: string[];
  tagIds: string[];
  tagMatch: TagMatch;
};

export const newRuleDraft = (): RuleDraft => ({
  action: "block",
  match: "kb",
  pattern: "",
  version: "",
  note: "",
  target: "all",
  companyIds: [],
  tagIds: [],
  tagMatch: "any",
});

export const ruleDraft = (rule: UpdateRule): RuleDraft => ({
  action: rule.action,
  match: rule.match,
  pattern: rule.pattern,
  version: rule.version ?? "",
  note: rule.note,
  target: rule.target,
  companyIds: [...rule.company_ids],
  tagIds: [...rule.tag_ids],
  tagMatch: rule.tag_match,
});

const ARCHITECTURE = /(?::[a-z0-9]+|\.(?:noarch|x86_64|i[3-6]86|aarch64|armv[67]hl|ppc64le|s390x|riscv64))$/u;

// The draft of a rule for an update a device has pending: its KB article,
// its package at that version, or its title.
export function draftFor(update: Pick<PendingUpdate, "id" | "title" | "kb" | "version">, manager: UpdateManager | null): RuleDraft {
  const draft = newRuleDraft();
  const kb = update.kb?.split(",")[0].trim();
  if (kb) return { ...draft, match: "kb", pattern: kb };
  if (manager === null || manager === "windows_update" || manager === "softwareupdate" || update.id.startsWith("patch:")) {
    return { ...draft, match: "update", pattern: update.title };
  }
  return { ...draft, match: "package", pattern: update.id.replace(ARCHITECTURE, ""), version: update.version ?? "" };
}

const KB = /^(?:KB)?\s*\d{4,9}$/iu;

// The draft as the API takes it, or the first reason it can't be saved. The
// server checks names and versions further.
export function ruleInput(draft: RuleDraft): { input: RuleInput } | { problem: string } {
  const pattern = draft.pattern.trim();
  const note = draft.note.trim();
  const problem = !pattern ? { kb: "Enter the update’s KB number.", package: "Enter the package’s name.", update: "Enter the update’s title or ID." }[draft.match]
    : draft.match === "kb" && !KB.test(pattern) ? "A KB number looks like KB5034441."
    : Array.from(pattern).length > MAX_PATTERN_CHARS ? `Keep it to ${MAX_PATTERN_CHARS} characters.`
    : draft.match !== "kb" && !/[\p{L}\p{N}]/u.test(pattern) ? "Name an update; * alone would cover every one."
    : Array.from(note).length > MAX_NOTE_CHARS ? `Keep the note to ${MAX_NOTE_CHARS} characters.`
    : draft.target === "companies" && !draft.companyIds.length ? "Choose at least one company."
    : draft.target === "tags" && !draft.tagIds.length ? "Choose at least one tag."
    : null;
  if (problem) return { problem };
  return {
    input: {
      action: draft.action,
      match: draft.match,
      pattern,
      version: draft.match === "package" ? draft.version.trim() || null : null,
      note,
      target: draft.target,
      company_ids: draft.target === "companies" ? draft.companyIds : [],
      tag_ids: draft.target === "tags" ? draft.tagIds : [],
      tag_match: draft.tagMatch,
    },
  };
}

// "openssl 3.0.13", "KB5034441": what a rule is about.
export const ruleSubject = (rule: Pick<UpdateRule, "pattern" | "version">) => (rule.version ? `${rule.pattern} ${rule.version}` : rule.pattern);

// Which devices a rule covers, in words.
export function ruleCoverage(rule: Pick<UpdateRule, "target" | "target_names" | "tag_ids" | "tag_match">) {
  if (rule.target === "all") return "Every device";
  if (rule.target === "companies") return `Devices of ${rule.target_names ?? "deleted companies"}`;
  return `Devices tagged ${rule.target_names ?? "with deleted tags"}${rule.tag_ids.length > 1 && rule.tag_match === "all" ? " (all of them)" : ""}`;
}
