import { LoaderCircle, X } from "lucide-react";
import { type RefObject, useCallback, useEffect, useId, useRef, useState } from "react";
import { Link } from "react-router";
import { formatDateTime } from "../../lib/format";
import { ModalDialog } from "../../lib/modal-dialog";
import { useResource } from "../../lib/use-resource";
import { fetchApplicationRun } from "../applications/applications-api";
import { RUN_STATUS_LABELS as APPLICATION_STATUS } from "../applications/model";
import { ApplicationResults } from "../applications/run-history";
import "../applications/applications.css";
import { RunResult } from "../toolbox/run-result";
import { fetchRun as fetchScriptRun } from "../toolbox/toolbox-api";
import { UpdateItems } from "../updates/install-history";
import { RUN_STATUS_LABELS as UPDATE_STATUS, runRebootText, runSummary } from "../updates/model";
import { fetchRun as fetchUpdateRun } from "../updates/updates-api";
import { useWorkspace } from "../workspace/workspace-context";
import { type RunTarget, runTarget } from "./run-target";

const LABELS = { script: "View output", updates: "View update result", applications: "View application result" };

// Keep the dialog outside the table. A live change that moves a device out
// of the filter must not interrupt someone reading its failure.
export function useRunDialog() {
  const { can } = useWorkspace();
  const [target, setTarget] = useState<RunTarget | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const resultButton = (row: Parameters<typeof runTarget>[0], className = "link-button") => {
    const run = runTarget(row, can);
    if (!run) return null;
    return (
      <button type="button" className={className} aria-haspopup="dialog" onClick={(event) => {
        opener.current = event.currentTarget;
        setTarget(run);
      }}>{LABELS[run.kind]}</button>
    );
  };
  const dialog = target && <RunDialog target={target} returnFocus={opener} onClose={() => setTarget(null)} />;
  return { resultButton, dialog };
}

function RunDialog({ target, returnFocus, onClose }: {
  target: RunTarget;
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
}) {
  const { authorizedFetch, can } = useWorkspace();
  const title = useId();
  const load = useCallback(async () => {
    const { kind, id } = target;
    switch (kind) {
      case "script": return { kind, run: await fetchScriptRun(authorizedFetch, id) } as const;
      case "updates": return { kind, run: await fetchUpdateRun(authorizedFetch, id) } as const;
      case "applications": return { kind, run: await fetchApplicationRun(authorizedFetch, id) } as const;
    }
  }, [target, authorizedFetch]);
  const { data, error, reload, reads } = useResource(load, "The result could not be loaded.");
  const reboot = data?.kind === "updates" && runRebootText(data.run, formatDateTime);
  useEffect(() => {
    if (error || data?.run.status !== "pending") return;
    const timer = window.setTimeout(reload, 2000);
    return () => window.clearTimeout(timer);
  }, [data, error, reads, reload]);

  return (
    <ModalDialog className="dialog toolbox-modal" labelledBy={title} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={title}>{target.deviceName}</h2>
      {error && <p role="alert" className="dialog-error">{error} <button type="button" className="link-button" onClick={reload}>Try again</button></p>}
      {!data && !error && <p className="page-status" role="status"><LoaderCircle size={16} className="spin" /> Loading the result…</p>}
      {data?.kind === "script" && <RunResult run={data.run} deviceName={target.deviceName} />}
      {data?.kind === "applications" && (
        <>
          <strong>{data.run.summary}</strong>
          <p role="status">{APPLICATION_STATUS[data.run.status]} · {formatDateTime(data.run.created_at)}</p>
          <ApplicationResults run={data.run} />
        </>
      )}
      {data?.kind === "updates" && (
        <>
          <strong>{data.run.kind === "scan" ? "Scan for updates" : "Install updates"}</strong>
          <p role="status">{UPDATE_STATUS[data.run.status]} · {formatDateTime(data.run.created_at)}</p>
          <p>{data.run.status === "pending" && data.run.progress ? data.run.progress : runSummary(data.run)}</p>
          {data.run.error && data.run.error !== runSummary(data.run) && <p className="error-text">{data.run.error}</p>}
          {reboot && <p>{reboot}</p>}
          {!!data.run.items?.length && <div className="table-scroll"><UpdateItems items={data.run.items} /></div>}
        </>
      )}
      <div className="dialog-actions">
        {target.kind !== "script" && can("devices.view") && <Link className="secondary-button" onClick={onClose} to={`/device?${new URLSearchParams({ id: target.deviceId, tab: target.kind })}`}>Device history</Link>}
        <button type="button" className="primary-button" onClick={onClose}>Done</button>
      </div>
    </ModalDialog>
  );
}
