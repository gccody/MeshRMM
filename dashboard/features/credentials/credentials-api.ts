// Requests to the stored credentials API (docs/credential-passthrough.md).
// Passwords go in and never come back.
import { type AuthorizedFetch, expectJson, expectOk, jsonBody } from "../../lib/http";
import type { CredentialInput, StoredCredential } from "./model";

// Whose credentials: a device's (its own and its company's) or a company's.
export type CredentialOwner = { kind: "device" | "company"; id: string };

const ownerPath = ({ kind, id }: CredentialOwner) => `/v1/${kind === "device" ? "agents" : "companies"}/${encodeURIComponent(id)}/credentials`;

export async function fetchCredentials(authorizedFetch: AuthorizedFetch, owner: CredentialOwner) {
  const { credentials } = await expectJson<{ credentials: StoredCredential[] }>(await authorizedFetch(ownerPath(owner)), "The credentials could not be loaded.");
  return credentials;
}

export async function createCredential(authorizedFetch: AuthorizedFetch, owner: CredentialOwner, input: Required<CredentialInput>) {
  return expectJson<StoredCredential>(await authorizedFetch(ownerPath(owner), jsonBody(input)), "The credential could not be added.");
}

// Leaving `password` out keeps the saved one.
export async function updateCredential(authorizedFetch: AuthorizedFetch, id: string, input: CredentialInput) {
  return expectJson<StoredCredential>(await authorizedFetch(`/v1/credentials/${encodeURIComponent(id)}`, jsonBody(input, "PUT")), "The credential could not be saved.");
}

export async function deleteCredential(authorizedFetch: AuthorizedFetch, id: string) {
  await expectOk(await authorizedFetch(`/v1/credentials/${encodeURIComponent(id)}`, { method: "DELETE" }), "The credential could not be deleted.");
}
