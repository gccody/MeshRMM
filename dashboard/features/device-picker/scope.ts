import type { Agent, Company } from "../agents/types.ts";

export type TargetDevice = Pick<Agent, "id" | "name" | "company_id" | "connected">;

// Use IDs throughout. Two companies can have identically named computers,
// and no company is a distinct part of a selection. On paged lists, hidden
// includes selected devices that haven't been loaded under the new filter.
export function selectionScope(devices: readonly TargetDevice[], companies: readonly Company[], shown?: ReadonlySet<string>) {
  const names = new Map(companies.map((company) => [company.id, company.name]));
  const companyName = (device: TargetDevice) => device.company_id
    ? names.get(device.company_id) ?? "Unknown company" : "No company";
  const ids = new Set<string>();
  let unassigned = 0;
  const hidden = new Set<string>();
  for (const device of devices) {
    if (device.company_id) ids.add(device.company_id);
    else unassigned++;
    if (shown && !shown.has(device.id)) hidden.add(device.id);
  }
  const company = ids.size === 1 ? names.get([...ids][0]) ?? "Unknown company" : `${ids.size} companies`;
  const summary = !ids.size ? "No company" : unassigned ? `${company} and ${unassigned} with no company` : company;
  return { summary, companyName, hidden };
}
