import { type AuthorizedFetch, expectJson, jsonBody } from "../../lib/http";
import type { Changes, SaveResult, ServerPage } from "./model";

export const LOAD_FAILED = "The server's settings could not be loaded.";

export const fetchServer = async (authorizedFetch: AuthorizedFetch) =>
  expectJson<ServerPage>(await authorizedFetch("/v1/server"), LOAD_FAILED);

export async function saveServer(authorizedFetch: AuthorizedFetch, revision: string, changes: Changes, acceptWarnings: boolean) {
  const body = { revision, changes, accept_warnings: acceptWarnings };
  return expectJson<SaveResult>(await authorizedFetch("/v1/server", jsonBody(body, "PUT")), "The settings could not be saved.");
}
