import type { Permission } from "../auth/types.ts";

type Source = {
  device_id: string;
  device_name: string | null;
  run_id?: string | null;
  script_run_id?: string | null;
  update_run_id?: string | null;
  application_run_id?: string | null;
};

export type RunTarget = {
  kind: "script" | "updates" | "applications";
  id: string;
  deviceId: string;
  deviceName: string;
};

// A row may change or disappear as the feed updates. Capture the exact run
// the technician clicked, even if a newer run fails on that same device.
// The server also checks ownership and company scope on every detail read.
export function runTarget(source: Source, can: (permission: Permission) => boolean): RunTarget | null {
  const device = { deviceId: source.device_id, deviceName: source.device_name ?? "Deleted device" };
  const script = source.run_id ?? source.script_run_id;
  if (script && (can("scripts.run") || can("audit.view") || can("automation.manage"))) return { ...device, kind: "script", id: script };
  if (source.update_run_id && can("updates.view")) return { ...device, kind: "updates", id: source.update_run_id };
  if (source.application_run_id && can("applications.view")) return { ...device, kind: "applications", id: source.application_run_id };
  return null;
}
