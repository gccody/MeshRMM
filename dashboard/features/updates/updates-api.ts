// Requests to the updates API.
import { type AuthorizedFetch, expectJson, expectOk, jsonBody } from "../../lib/http";
import type { Job } from "../automation/model";
import { type DeviceUpdates, type FleetFilters, type FleetPage, type InstallChoice, type RebootBehavior, type RunKind, type UpdateCategory, type UpdateRun, fleetPagePath, installBody } from "./model";
import type { RuleInput, UpdateRule } from "./rules";

const device = (id: string) => `/v1/agents/${encodeURIComponent(id)}/updates`;

export async function fetchDeviceUpdates(authorizedFetch: AuthorizedFetch, deviceId: string) {
  return expectJson<DeviceUpdates>(await authorizedFetch(device(deviceId)), "The device’s updates could not be loaded.");
}

// Asks the online device to scan; returns the scan's run.
export async function requestScan(authorizedFetch: AuthorizedFetch, deviceId: string) {
  return expectJson<UpdateRun>(await authorizedFetch(`${device(deviceId)}/scan`, jsonBody({})), "The device could not be asked to scan for updates.");
}

export async function startInstall(authorizedFetch: AuthorizedFetch, deviceId: string, choice: InstallChoice) {
  return expectJson<UpdateRun>(await authorizedFetch(`${device(deviceId)}/install`, jsonBody(installBody(choice))), "The install could not be started.");
}

export async function fetchRuns(authorizedFetch: AuthorizedFetch, { deviceId, kind, limit }: { deviceId?: string; kind?: RunKind; limit?: number }) {
  const params = new URLSearchParams();
  if (deviceId) params.set("device_id", deviceId);
  if (kind) params.set("kind", kind);
  if (limit) params.set("limit", String(limit));
  const query = params.toString();
  const { runs } = await expectJson<{ runs: UpdateRun[] }>(await authorizedFetch(`/v1/update-runs${query ? `?${query}` : ""}`), "The update history could not be loaded.");
  return runs;
}

export async function fetchRun(authorizedFetch: AuthorizedFetch, id: string) {
  return expectJson<UpdateRun>(await authorizedFetch(`/v1/update-runs/${encodeURIComponent(id)}`), "The install could not be loaded.");
}

// The filters' page of the fleet from `offset`, or with a `limit` of 0 the
// counts alone.
export async function fetchFleetPage(authorizedFetch: AuthorizedFetch, filters: FleetFilters, offset: number, limit?: number) {
  return expectJson<FleetPage>(await authorizedFetch(fleetPagePath(filters, offset, limit)), "The devices’ updates could not be loaded.");
}

// A job that scans, or installs updates, on chosen devices.
export type UpdateJobInput =
  | { action: "scan" }
  | { action: "install"; categories: UpdateCategory[]; reboot: RebootBehavior; reboot_delay_minutes: number; reboot_postpones: number; reboot_postpone_minutes: number };

export async function startUpdateJob(authorizedFetch: AuthorizedFetch, deviceIds: readonly string[], updates: UpdateJobInput, offline: { offline: "skip" | "wait"; wait_hours: number }) {
  const body = { updates, target: "devices", device_ids: [...deviceIds], company_ids: [], ...offline };
  return expectJson<Job>(await authorizedFetch("/v1/jobs", jsonBody(body)), updates.action === "scan" ? "The scan could not be started." : "The install could not be started.");
}

const RULES = "/v1/update-rules";

export async function fetchRules(authorizedFetch: AuthorizedFetch) {
  const { rules } = await expectJson<{ rules: UpdateRule[] }>(await authorizedFetch(RULES), "The rules could not be loaded.");
  return rules;
}

export async function createRule(authorizedFetch: AuthorizedFetch, input: RuleInput) {
  return expectJson<UpdateRule>(await authorizedFetch(RULES, jsonBody(input)), "The rule could not be added.");
}

export async function updateRule(authorizedFetch: AuthorizedFetch, id: string, input: RuleInput) {
  return expectJson<UpdateRule>(await authorizedFetch(`${RULES}/${encodeURIComponent(id)}`, jsonBody(input, "PUT")), "The rule could not be saved.");
}

export async function deleteRule(authorizedFetch: AuthorizedFetch, id: string) {
  await expectOk(await authorizedFetch(`${RULES}/${encodeURIComponent(id)}`, { method: "DELETE" }), "The rule could not be deleted.");
}
