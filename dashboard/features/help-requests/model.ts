// Help requests devices' users send from the tray, as the server sends them,
// and how the website words them. See docs/request-help.md. Imports carry the
// .ts extension so node:test can load this module directly.
export type HelpRequestStatus = "open" | "claimed" | "closed" | "cancelled";

export type HelpRequest = {
  id: string;
  device_id: string;
  device_name: string;
  company_id: string | null;
  company_name: string | null;
  // The device's user who asked.
  user_name: string;
  message: string;
  status: HelpRequestStatus;
  has_screenshot: boolean;
  asked_at: number;
  received_at: number;
  // Until when whoever claimed it connects without the user being asked.
  approval_until: number;
  claimed_by_user_id: string | null;
  claimed_by: string | null;
  claimed_at: number | null;
  closed_by: string | null;
  ended_at: number | null;
};

export type HelpEvent = { type: "help_request"; request: HelpRequest } | { type: "help_requests_resync" };

export const STATUS_LABELS: Record<HelpRequestStatus, string> = {
  open: "Waiting",
  claimed: "Claimed",
  closed: "Closed",
  cancelled: "Cancelled",
};

export const STATUS_TONES: Record<HelpRequestStatus, "problem" | "pending" | "success"> = {
  open: "problem",
  claimed: "pending",
  closed: "success",
  cancelled: "success",
};

export const hasEnded = (request: Pick<HelpRequest, "status">) => request.status === "closed" || request.status === "cancelled";

// The help request event in a socket message, or null for another kind of
// message.
export function parseHelpEvent(event: unknown): HelpEvent | null {
  if (!event || typeof event !== "object") return null;
  const value = event as Record<string, unknown>;
  if (value.type === "help_requests_resync") return { type: "help_requests_resync" };
  if (value.type === "help_request" && isHelpRequest(value.request)) return { type: "help_request", request: value.request };
  return null;
}

function isHelpRequest(value: unknown): value is HelpRequest {
  if (!value || typeof value !== "object") return false;
  const request = value as Record<string, unknown>;
  return typeof request.id === "string" && typeof request.device_id === "string" && typeof request.message === "string"
    && typeof request.asked_at === "number" && typeof request.status === "string" && Object.hasOwn(STATUS_LABELS, request.status);
}

// A changed request in the list it belongs in, of those that ended or those
// that haven't, and out of the other; newest first.
export function applyRequest(requests: readonly HelpRequest[], request: HelpRequest, ended: boolean): HelpRequest[] {
  const others = requests.filter((candidate) => candidate.id !== request.id);
  if (hasEnded(request) !== ended) return others;
  return [request, ...others].sort((left, right) => right.received_at - left.received_at || right.id.localeCompare(left.id));
}

// The queue's order: requests nobody has claimed first, the longest waiting
// on top.
export const queueOrder = (requests: readonly HelpRequest[]) =>
  [...requests].sort((left, right) => Number(left.status !== "open") - Number(right.status !== "open") || left.asked_at - right.asked_at);

// How many wait for a technician.
export const waiting = (requests: readonly HelpRequest[]) => requests.filter((request) => request.status === "open").length;

// How connecting to the request's device goes: without asking the user
// again, after its approval ran out, or not from this request.
export function approval(request: Pick<HelpRequest, "status" | "claimed_by_user_id" | "approval_until">, userId: string, now: number): "given" | "expired" | "none" {
  if (request.status !== "claimed" || request.claimed_by_user_id !== userId) return "none";
  return now < request.approval_until ? "given" : "expired";
}

// The message on one line, for the list.
export function excerpt(message: string, longest = 140) {
  const line = message.replace(/\s+/gu, " ").trim();
  const characters = Array.from(line);
  return characters.length <= longest ? line : `${characters.slice(0, longest - 1).join("").trimEnd()}…`;
}
