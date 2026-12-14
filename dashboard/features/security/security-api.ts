import { type AuthorizedFetch, expectJson, jsonBody, requestError } from "../../lib/http";
import { type DevicePosture, type RevealedKey, type SecurityFilters, type SecurityPage, securityPagePath } from "./model";

const device = (id: string) => `/v1/agents/${encodeURIComponent(id)}`;

// The device's latest posture, or null until it reported one.
export async function fetchPosture(authorizedFetch: AuthorizedFetch, deviceId: string): Promise<DevicePosture | null> {
  const response = await authorizedFetch(`${device(deviceId)}/security`);
  if (response.status === 404) {
    const error = await requestError(response, "The device’s security could not be loaded.");
    if (error.code === "not_reported") return null;
    throw error;
  }
  return expectJson<DevicePosture>(response, "The device’s security could not be loaded.");
}

// Asks the online Agent to check its posture now.
export async function requestCheck(authorizedFetch: AuthorizedFetch, deviceId: string) {
  const response = await authorizedFetch(`${device(deviceId)}/security/check`, { method: "POST" });
  if (!response.ok) throw await requestError(response, "The device could not be asked to check its security.");
  await response.body?.cancel();
}

// A recovery key's value; the server records who revealed it.
export async function revealRecoveryKey(authorizedFetch: AuthorizedFetch, deviceId: string, keyId: string) {
  return expectJson<RevealedKey>(
    await authorizedFetch(`${device(deviceId)}/recovery-keys/${encodeURIComponent(keyId)}/reveal`, jsonBody({})),
    "The recovery key could not be revealed.",
  );
}

// A page of devices for the filters, from `offset`, with the counts.
export async function fetchSecurityPage(authorizedFetch: AuthorizedFetch, filters: SecurityFilters, offset: number, limit?: number) {
  return expectJson<SecurityPage>(await authorizedFetch(securityPagePath(filters, offset, limit)), "The devices could not be loaded.");
}
