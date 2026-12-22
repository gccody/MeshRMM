// Requests to the tray settings and self-service API.
import { type AuthorizedFetch, expectJson, expectOk, jsonBody } from "../../lib/http";
import type { SelfServiceItem, TraySettings, TraySettingsInput } from "./model";

const settingsPath = (companyId: string | null) => companyId ? `/v1/tray/settings/${encodeURIComponent(companyId)}` : "/v1/tray/settings";
type Settings = { settings: TraySettings[] };

export async function fetchSettings(authorizedFetch: AuthorizedFetch) {
  return (await expectJson<Settings>(await authorizedFetch(settingsPath(null)), "The tray settings could not be loaded.")).settings;
}

export async function saveSettings(authorizedFetch: AuthorizedFetch, companyId: string | null, input: TraySettingsInput) {
  return (await expectJson<Settings>(await authorizedFetch(settingsPath(companyId), jsonBody(input, "PUT")), "The tray settings could not be saved.")).settings;
}

export async function resetSettings(authorizedFetch: AuthorizedFetch, companyId: string) {
  return (await expectJson<Settings>(await authorizedFetch(settingsPath(companyId), { method: "DELETE" }), "The company’s settings could not be removed.")).settings;
}

export async function fetchItems(authorizedFetch: AuthorizedFetch) {
  return (await expectJson<{ items: SelfServiceItem[] }>(await authorizedFetch("/v1/tray/items"), "The self-service items could not be loaded.")).items;
}

export async function saveItem(authorizedFetch: AuthorizedFetch, id: string | null, input: unknown) {
  const response = id
    ? await authorizedFetch(`/v1/tray/items/${encodeURIComponent(id)}`, jsonBody(input, "PUT"))
    : await authorizedFetch("/v1/tray/items", jsonBody(input));
  return expectJson<SelfServiceItem>(response, "The item could not be saved.");
}

export async function deleteItem(authorizedFetch: AuthorizedFetch, id: string) {
  await expectOk(await authorizedFetch(`/v1/tray/items/${encodeURIComponent(id)}`, { method: "DELETE" }), "The item could not be deleted.");
}
