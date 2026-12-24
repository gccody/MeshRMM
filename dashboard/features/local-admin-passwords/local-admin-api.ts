// Requests to the local administrator passwords API
// (docs/local-admin-passwords.md).
import { type AuthorizedFetch, expectJson, expectOk, jsonBody } from "../../lib/http";
import type { DeviceStatus, LocalAdminPolicy, PolicyInput, Revealed } from "./model";

const POLICIES = "/v1/local-admin-passwords/policies";
const devicePath = (id: string) => `/v1/agents/${encodeURIComponent(id)}/local-admin-password`;

export async function fetchPolicies(authorizedFetch: AuthorizedFetch) {
  const { policies } = await expectJson<{ policies: LocalAdminPolicy[] }>(await authorizedFetch(POLICIES), "The policies could not be loaded.");
  return policies;
}

export async function createPolicy(authorizedFetch: AuthorizedFetch, input: PolicyInput) {
  return expectJson<LocalAdminPolicy>(await authorizedFetch(POLICIES, jsonBody(input)), "The policy could not be added.");
}

export async function updatePolicy(authorizedFetch: AuthorizedFetch, id: string, input: PolicyInput) {
  return expectJson<LocalAdminPolicy>(await authorizedFetch(`${POLICIES}/${encodeURIComponent(id)}`, jsonBody(input, "PUT")), "The policy could not be saved.");
}

export async function deletePolicy(authorizedFetch: AuthorizedFetch, id: string) {
  await expectOk(await authorizedFetch(`${POLICIES}/${encodeURIComponent(id)}`, { method: "DELETE" }), "The policy could not be deleted.");
}

export async function reorderPolicies(authorizedFetch: AuthorizedFetch, ids: readonly string[]) {
  const { policies } = await expectJson<{ policies: LocalAdminPolicy[] }>(await authorizedFetch(`${POLICIES}/order`, jsonBody({ ids }, "PUT")), "The policies could not be reordered.");
  return policies;
}

export async function fetchDeviceStatus(authorizedFetch: AuthorizedFetch, deviceId: string) {
  return expectJson<DeviceStatus>(await authorizedFetch(devicePath(deviceId)), "The local admin password could not be loaded.");
}

// Recorded in the audit log, and with its policy's setting the password is
// rotated some hours after.
export async function revealPassword(authorizedFetch: AuthorizedFetch, deviceId: string) {
  return expectJson<Revealed>(await authorizedFetch(`${devicePath(deviceId)}/reveal`, jsonBody({})), "The password could not be revealed.");
}

// Forgets the last password of an account managed before. The account itself
// stays as it is on the device.
export async function dismissFormer(authorizedFetch: AuthorizedFetch, deviceId: string, rotationId: string) {
  await expectOk(await authorizedFetch(`${devicePath(deviceId)}/former/${encodeURIComponent(rotationId)}`, { method: "DELETE" }), "The password could not be dismissed.");
}

export async function rotatePassword(authorizedFetch: AuthorizedFetch, deviceId: string) {
  return expectJson<DeviceStatus>(await authorizedFetch(`${devicePath(deviceId)}/rotate`, jsonBody({})), "The password could not be rotated.");
}
