// Requests to the backups API.
import { type AuthorizedFetch, expectJson, expectOk, jsonBody } from "../../lib/http";
import type { Backups } from "./model";

export async function fetchBackups(authorizedFetch: AuthorizedFetch) {
  return expectJson<Backups>(await authorizedFetch("/v1/backups"), "The backups could not be loaded.");
}

export async function saveBackupSettings(authorizedFetch: AuthorizedFetch, input: unknown) {
  await expectOk(await authorizedFetch("/v1/backups/settings", jsonBody(input, "PUT")), "The backup settings could not be saved.");
}

export async function backUpNow(authorizedFetch: AuthorizedFetch) {
  await expectOk(await authorizedFetch("/v1/backups/run", jsonBody({})), "The backup could not be started.");
}
