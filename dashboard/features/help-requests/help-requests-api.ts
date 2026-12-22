// Requests to the help requests API.
import { type AuthorizedFetch, expectJson, jsonBody, requestError } from "../../lib/http";
import type { HelpRequest } from "./model";

const path = (id: string) => `/v1/help-requests/${encodeURIComponent(id)}`;

export async function fetchRequests(authorizedFetch: AuthorizedFetch, ended: boolean) {
  const { requests } = await expectJson<{ requests: HelpRequest[] }>(await authorizedFetch(`/v1/help-requests?ended=${ended}`), "The help requests could not be loaded.");
  return requests;
}

export async function fetchRequest(authorizedFetch: AuthorizedFetch, id: string) {
  return expectJson<HelpRequest>(await authorizedFetch(path(id)), "The help request could not be loaded.");
}

export type Step = "claim" | "release" | "close";

const FAILED: Record<Step, string> = {
  claim: "The request could not be claimed.",
  release: "The request could not be put back.",
  close: "The request could not be closed.",
};

export async function takeStep(authorizedFetch: AuthorizedFetch, id: string, step: Step) {
  return expectJson<HelpRequest>(await authorizedFetch(`${path(id)}/${step}`, jsonBody({})), FAILED[step]);
}

// Each look is recorded in the audit log, so nothing loads it unasked.
export async function fetchScreenshot(authorizedFetch: AuthorizedFetch, id: string) {
  const response = await authorizedFetch(`${path(id)}/screenshot`);
  if (!response.ok) throw await requestError(response, "The screenshot could not be loaded.");
  return response.blob();
}
