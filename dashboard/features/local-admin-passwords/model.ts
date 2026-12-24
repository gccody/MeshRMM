// Local administrator passwords, as the API gives them (see
// docs/local-admin-passwords.md), the checks the server makes of a policy,
// and how the website words a device's state. Imports carry the .ts
// extension so node:test can load this module directly.
import type { TagMatch } from "../tags/model.ts";

export type CharacterSet = "complex" | "alphanumeric" | "readable";
export type PolicyTargetKind = "all" | "companies" | "tags";
export type DevicePlatform = "windows" | "macos" | "linux";

export type LocalAdminPolicy = {
  id: string;
  name: string;
  position: number;
  enabled: boolean;
  target: PolicyTargetKind;
  company_ids: string[];
  tag_ids: string[];
  tag_match: TagMatch;
  // The companies or tags in words, such as "Acme and Globex".
  target_names: string | null;
  // Null: Windows's built-in Administrator, whatever it is called.
  windows_account: string | null;
  // Null: the policy manages no macOS or Linux account.
  unix_account: string | null;
  create_account: boolean;
  enable_account: boolean;
  password_length: number;
  character_set: CharacterSet;
  rotation_days: number;
  rotate_after_reveal_hours: number | null;
  revision: number;
  created_at: number;
  updated_at: number;
};

export type Rotation = {
  id: string;
  reason: "initial" | "schedule" | "manual" | "after_reveal" | "policy_change";
  requested_by: { user_id: string; name: string } | null;
  account: string | null;
  outcome: "sent" | "unknown" | "set" | "failed";
  error: string | null;
  attempts: number;
  started_at: number;
  finished_at: number | null;
};

// A device's managed password, without the password.
export type DeviceStatus = {
  managed: boolean;
  unmanaged_reason: "no_policy" | "no_account" | null;
  policy: { id: string; name: string } | null;
  platform: DevicePlatform | null;
  // The account the policy manages; null for Windows's built-in Administrator.
  policy_account: string | null;
  character_set: CharacterSet | null;
  // The account the current password is set on, as the Agent named it.
  account: string | null;
  has_password: boolean;
  set_at: number | null;
  next_rotation_at: number | null;
  // A password sent to the device and not confirmed: `sent` waits for its
  // answer, `unknown` was never answered and is being sent again.
  pending: { rotation_id: string; state: "sent" | "unknown"; account: string | null; sent_at: number | null } | null;
  requested_at: number | null;
  rotate_after_reveal_at: number | null;
  failures: number;
  retry_at: number | null;
  last_error: string | null;
  former_accounts: FormerAccount[];
  history: Rotation[];
};

// An account the policy managed before another one. Nothing changes its
// password any more, so the server keeps the last one until it is dismissed.
export type FormerAccount = {
  // The rotation that set its last password, which names it to the API.
  rotation_id: string;
  account: string;
  set_at: number;
  replaced_at: number;
};

export type RevealedPassword = {
  rotation_id: string;
  account: string | null;
  password: string;
  // `current`: the Agent confirmed it. `pending`: sent and not confirmed.
  // `former`: the last one of an account managed before.
  state: "current" | "pending" | "former";
  since: number | null;
};

export type Revealed = {
  passwords: RevealedPassword[];
  // Either password may be the one the device has.
  in_doubt: boolean;
  rotate_at: number | null;
};

export const MAX_NAME_CHARS = 120;
export const MIN_PASSWORD_LENGTH = 14;
export const MAX_PASSWORD_LENGTH = 64;
export const MAX_ROTATION_DAYS = 365;
export const MAX_AFTER_REVEAL_HOURS = 168;
export const MAX_WINDOWS_ACCOUNT_CHARS = 20;
export const MAX_UNIX_ACCOUNT_CHARS = 32;

export const CHARACTER_SETS: Record<CharacterSet, { label: string; help: string }> = {
  complex: { label: "Letters, digits and symbols", help: "The strongest for its length. Every password has each kind." },
  alphanumeric: { label: "Letters and digits", help: "For prompts and tools that mishandle symbols." },
  readable: { label: "Easy to read aloud", help: "Letters and digits without look-alikes such as 0 and O, or 1, l and I." },
};

export const REASON_LABELS: Record<Rotation["reason"], string> = {
  initial: "First password",
  schedule: "On schedule",
  manual: "Asked for",
  after_reveal: "After a reveal",
  policy_change: "Policy changed",
};

export const OUTCOME_LABELS: Record<Rotation["outcome"], string> = {
  sent: "Waiting for the device",
  unknown: "Unconfirmed",
  set: "Set",
  failed: "Failed",
};

export const REVEALED_LABELS: Record<RevealedPassword["state"], string> = {
  current: "Password",
  pending: "Unconfirmed new password",
  former: "Last password",
};

// eslint-disable-next-line no-control-regex
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/u;
const WINDOWS_FORBIDDEN = /["/\\[\]:;|=,+*?<>@]/u;
const UNIX_ACCOUNT = /^[a-z_][a-z0-9_.-]*$/u;

// What the editor holds: numbers as typed.
export type PolicyDraft = {
  name: string;
  enabled: boolean;
  target: PolicyTargetKind;
  companyIds: string[];
  tagIds: string[];
  tagMatch: TagMatch;
  // Blank: the built-in Administrator.
  windowsAccount: string;
  // Blank: no macOS or Linux account.
  unixAccount: string;
  createAccount: boolean;
  enableAccount: boolean;
  passwordLength: string;
  characterSet: CharacterSet;
  rotationDays: string;
  // Blank: no rotation after a reveal.
  afterRevealHours: string;
};

export type PolicyInput = {
  name: string;
  enabled: boolean;
  target: PolicyTargetKind;
  company_ids: string[];
  tag_ids: string[];
  tag_match: TagMatch;
  windows_account: string | null;
  unix_account: string | null;
  create_account: boolean;
  enable_account: boolean;
  password_length: number;
  character_set: CharacterSet;
  rotation_days: number;
  rotate_after_reveal_hours: number | null;
};

export const newPolicyDraft = (everyDevice: boolean): PolicyDraft => ({
  name: "",
  enabled: true,
  target: everyDevice ? "all" : "companies",
  companyIds: [],
  tagIds: [],
  tagMatch: "any",
  windowsAccount: "",
  unixAccount: "",
  createAccount: false,
  enableAccount: false,
  passwordLength: "20",
  characterSet: "complex",
  rotationDays: "30",
  afterRevealHours: "",
});

export const policyDraft = (policy: LocalAdminPolicy): PolicyDraft => ({
  name: policy.name,
  enabled: policy.enabled,
  target: policy.target,
  companyIds: [...policy.company_ids],
  tagIds: [...policy.tag_ids],
  tagMatch: policy.tag_match,
  windowsAccount: policy.windows_account ?? "",
  unixAccount: policy.unix_account ?? "",
  createAccount: policy.create_account,
  enableAccount: policy.enable_account,
  passwordLength: String(policy.password_length),
  characterSet: policy.character_set,
  rotationDays: String(policy.rotation_days),
  afterRevealHours: policy.rotate_after_reveal_hours === null ? "" : String(policy.rotate_after_reveal_hours),
});

export function windowsAccountProblem(name: string): string | null {
  if (!name) return null;
  if (Array.from(name).length > MAX_WINDOWS_ACCOUNT_CHARS) return `A Windows account name has at most ${MAX_WINDOWS_ACCOUNT_CHARS} characters.`;
  if (CONTROL.test(name) || WINDOWS_FORBIDDEN.test(name)) return "A Windows account name can’t contain \" / \\ [ ] : ; | = , + * ? < > @.";
  if (/^[. ]+$/u.test(name)) return "A Windows account name needs more than dots and spaces.";
  return null;
}

export function unixAccountProblem(name: string): string | null {
  if (!name) return null;
  if (name.length > MAX_UNIX_ACCOUNT_CHARS) return `A macOS and Linux account name has at most ${MAX_UNIX_ACCOUNT_CHARS} characters.`;
  if (!UNIX_ACCOUNT.test(name)) return "A macOS and Linux account name starts with a lowercase letter or _, followed by lowercase letters, digits, _, - or .";
  if (name === "root") return "MeshRMM doesn’t manage root’s password.";
  return null;
}

const whole = (text: string) => (/^\d+$/u.test(text.trim()) ? Number(text.trim()) : Number.NaN);

// The draft as the API takes it, or the first reason it can't be saved.
export function policyInput(draft: PolicyDraft): { input: PolicyInput } | { problem: string } {
  const name = draft.name.trim();
  const windowsAccount = draft.windowsAccount.trim();
  const unixAccount = draft.unixAccount.trim();
  const length = whole(draft.passwordLength);
  const days = whole(draft.rotationDays);
  const hours = draft.afterRevealHours.trim() === "" ? null : whole(draft.afterRevealHours);
  const problem = !name ? "Give the policy a name."
    : Array.from(name).length > MAX_NAME_CHARS ? `A name has at most ${MAX_NAME_CHARS} characters.`
    : CONTROL.test(name) ? "A name can’t contain control characters."
    : draft.target === "companies" && !draft.companyIds.length ? "Choose at least one company."
    : draft.target === "tags" && !draft.tagIds.length ? "Choose at least one tag."
    : windowsAccountProblem(windowsAccount) ?? unixAccountProblem(unixAccount)
    ?? (!(length >= MIN_PASSWORD_LENGTH && length <= MAX_PASSWORD_LENGTH) ? `A password is ${MIN_PASSWORD_LENGTH} to ${MAX_PASSWORD_LENGTH} characters long.`
    : !(days >= 1 && days <= MAX_ROTATION_DAYS) ? `Rotate every 1 to ${MAX_ROTATION_DAYS} days.`
    : hours !== null && !(hours >= 1 && hours <= MAX_AFTER_REVEAL_HOURS) ? `Rotate 1 to ${MAX_AFTER_REVEAL_HOURS} hours after a reveal, or leave it blank.`
    : null);
  if (problem) return { problem };
  return {
    input: {
      name,
      enabled: draft.enabled,
      target: draft.target,
      company_ids: draft.target === "companies" ? draft.companyIds : [],
      tag_ids: draft.target === "tags" ? draft.tagIds : [],
      tag_match: draft.tagMatch,
      windows_account: windowsAccount || null,
      unix_account: unixAccount || null,
      create_account: draft.createAccount,
      enable_account: draft.enableAccount,
      password_length: length,
      character_set: draft.characterSet,
      rotation_days: days,
      rotate_after_reveal_hours: hours,
    },
  };
}

// Whether saving the draft over `policy` gives its devices new passwords,
// as the server decides: a change to what it sets on them.
export function rotatesDevices(policy: LocalAdminPolicy, input: PolicyInput) {
  return policy.windows_account !== input.windows_account
    || policy.unix_account !== input.unix_account
    || policy.create_account !== input.create_account
    || policy.enable_account !== input.enable_account
    || policy.password_length !== input.password_length
    || policy.character_set !== input.character_set;
}

// Which devices a policy covers, in words.
export function coverage(policy: Pick<LocalAdminPolicy, "target" | "target_names" | "tag_match" | "tag_ids">) {
  if (policy.target === "all") return "Every device";
  const names = policy.target_names ?? (policy.target === "companies" ? "chosen companies" : "chosen tags");
  if (policy.target === "companies") return `Devices of ${names}`;
  return `Devices tagged ${names}${policy.tag_match === "all" && policy.tag_ids.length > 1 ? " (all of them)" : ""}`;
}

// The accounts a policy manages, in words.
export function accounts(policy: Pick<LocalAdminPolicy, "windows_account" | "unix_account">) {
  const windows = policy.windows_account ? `“${policy.windows_account}” on Windows` : "The built-in Administrator on Windows";
  return policy.unix_account ? `${windows}, “${policy.unix_account}” on macOS and Linux` : `${windows}; macOS and Linux not managed`;
}

export function everyText(days: number) {
  return days === 1 ? "Every day" : days % 7 === 0 && days <= 28 ? (days === 7 ? "Every week" : `Every ${days / 7} weeks`) : `Every ${days} days`;
}

// Puts the policy `id` `by` places earlier or later: the order the API takes.
export function moved(policies: readonly Pick<LocalAdminPolicy, "id">[], id: string, by: -1 | 1) {
  const ids = policies.map((policy) => policy.id);
  const index = ids.indexOf(id);
  const to = index + by;
  if (index < 0 || to < 0 || to >= ids.length) return ids;
  [ids[index], ids[to]] = [ids[to], ids[index]];
  return ids;
}

// The account a device's password is for, as its page names it.
export function accountName(status: Pick<DeviceStatus, "account" | "policy_account" | "platform">) {
  return status.account ?? status.policy_account ?? (status.platform === "windows" ? "Administrator" : null);
}

// Why a device's password isn't managed, or what is happening to it, in
// one sentence; null when nothing needs saying.
export function stateText(status: DeviceStatus, now = Date.now()): string | null {
  if (!status.managed) {
    if (status.unmanaged_reason === "no_account" && status.policy) return `The policy “${status.policy.name}” covers this device but manages no macOS or Linux account.`;
    return status.has_password ? "No policy covers this device any more. Its last password stays here, and nothing rotates it." : "No policy covers this device.";
  }
  if (status.pending?.state === "sent") return "A new password was sent to the device; waiting for it to confirm.";
  if (status.pending?.state === "unknown") {
    return "The device didn’t confirm the new password, so it may have either. Both are shown when you reveal, and the new one is sent again until the device confirms it.";
  }
  if (status.retry_at !== null && status.retry_at > now && status.last_error) return `The last rotation failed: ${status.last_error}`;
  if (status.requested_at !== null) return "A rotation was asked for; it starts when the device connects.";
  if (!status.has_password) return "The device gets its first password when it connects.";
  return null;
}
