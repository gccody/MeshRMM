import { useCallback } from "react";
import { Link } from "react-router";
import { formatDateTime } from "../../lib/format";
import { expectJson } from "../../lib/http";
import { useResource } from "../../lib/use-resource";
import { VIEW_PATHS } from "../workspace/views";
import { useWorkspace } from "../workspace/workspace-context";
import { type AuditOutput, outputState } from "./model";

const FAILED = "The audit log's export status could not be loaded.";

// Where the server sends the audit log, and whether it arrives.
export function useAuditExports() {
  const { authorizedFetch } = useWorkspace();
  const load = useCallback(async () => (
    (await expectJson<{ outputs: AuditOutput[] }>(await authorizedFetch("/v1/audit/exports"), FAILED)).outputs
  ), [authorizedFetch]);
  return useResource(load, FAILED);
}

// Shows nothing on a server that keeps the log only in its database.
export function AuditExports({ outputs, error }: { outputs: AuditOutput[] | null; error: string | null }) {
  const { can } = useWorkspace();
  if (!error && !outputs?.length) return null;
  return (
    <section className="panel">
      <div className="panel-header"><div><h2>Export</h2><span>{can("server.manage") ? <>Set on the <Link to={`${VIEW_PATHS.server}#audit`}>Server page</Link></> : "Set on the Server page"}</span></div></div>
      {error && <p role="alert" className="form-error table-message">{error}</p>}
      {!!outputs?.length && (
        <div className="table-scroll">
          <table className="data-table" aria-label="Audit log export">
            <thead><tr><th scope="col">Output</th><th scope="col">State</th><th scope="col" className="numeric">Events waiting</th><th scope="col">Last delivered</th></tr></thead>
            <tbody>
              {outputs.map((output) => {
                const { label, badge } = outputState(output);
                return (
                  <tr key={output.name}>
                    <td><strong>{output.name}</strong><span className="mono-detail">{output.destination}</span></td>
                    <td>
                      <span className={`badge ${badge}`}>{label}</span>
                      {output.error && <p className="audit-export-error">Since {formatDateTime(output.failing_since)}: {output.error}</p>}
                    </td>
                    <td className="numeric">{output.pending.toLocaleString()}</td>
                    <td>{formatDateTime(output.last_delivered_at)}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}
