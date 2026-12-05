// Stored credentials for credential passthrough, as the API gives them (see
// docs/credential-passthrough.md), and the checks the server makes of them.
// Imports carry the .ts extension so node:test can load this module directly.

export type CredentialOwnerKind = "device" | "company";

export type StoredCredential = {
  id: string;
  name: string;
  username: string;
  owner: CredentialOwnerKind;
  company_id: string | null;
  device_id: string | null;
  created_at: number;
  updated_at: number;
  // Null once its user is deleted.
  updated_by: { user_id: string; name: string } | null;
};

// The longest name, in characters.
export const MAX_NAME_CHARS = 80;
// The longest username and password, in UTF-16 code units, which is what a
// Windows prompt holds and what a JavaScript string's length counts.
export const MAX_USERNAME_UNITS = 513;
export const MAX_PASSWORD_UNITS = 256;

// eslint-disable-next-line no-control-regex
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/u;

export function nameProblem(name: string): string | null {
  const trimmed = name.trim();
  if (!trimmed) return "Give the credential a name.";
  if (Array.from(trimmed).length > MAX_NAME_CHARS) return `A name has at most ${MAX_NAME_CHARS} characters.`;
  if (CONTROL.test(trimmed)) return "A name can’t contain control characters.";
  return null;
}

// Checked as it is sent: trimmed.
export function usernameProblem(username: string): string | null {
  const trimmed = username.trim();
  if (!trimmed) return "Enter the username, such as .\\Administrator or CONTOSO\\admin.";
  if (trimmed.length > MAX_USERNAME_UNITS) return `A username has at most ${MAX_USERNAME_UNITS} characters.`;
  if (CONTROL.test(trimmed)) return "A username can’t contain control characters.";
  return null;
}

export function passwordProblem(password: string): string | null {
  if (!password) return "Enter the password.";
  if (password.length > MAX_PASSWORD_UNITS) return `A password has at most ${MAX_PASSWORD_UNITS} characters.`;
  if (password.includes("\0")) return "A password can’t contain a NUL character.";
  return null;
}

// What the editor holds. On an existing credential an empty password keeps
// the saved one.
export type CredentialDraft = { name: string; username: string; password: string };

export type CredentialInput = { name: string; username: string; password?: string };

// The draft as the API takes it, or the first reason it can't be saved.
export function credentialInput(draft: CredentialDraft, editing: boolean): { input: CredentialInput } | { problem: string } {
  const problem = nameProblem(draft.name)
    ?? usernameProblem(draft.username)
    ?? (editing && draft.password === "" ? null : passwordProblem(draft.password));
  if (problem) return { problem };
  const input: CredentialInput = { name: draft.name.trim(), username: draft.username.trim() };
  if (draft.password !== "") input.password = draft.password;
  return { input };
}

// A device's own credentials first, then its company's, each by name, as
// the server lists them.
export function sortCredentials(credentials: readonly StoredCredential[]) {
  const rank = (credential: StoredCredential) => (credential.owner === "device" ? 0 : 1);
  return [...credentials].sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
}

// Whether another of the owner's credentials already has the name, which
// the server compares ignoring case.
export function nameTaken(credentials: readonly StoredCredential[], name: string, owner: CredentialOwnerKind, exceptId?: string) {
  const folded = name.trim().toLowerCase();
  return credentials.some((credential) => credential.owner === owner && credential.id !== exceptId && credential.name.toLowerCase() === folded);
}
