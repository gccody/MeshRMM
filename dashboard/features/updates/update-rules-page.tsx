import { useConfirmation } from "../../lib/confirmation";
import { Ban, CircleAlert, LoaderCircle, Pencil, Plus, Trash2, X } from "lucide-react";
import { useCallback, useRef, useState } from "react";
import { formatDateTime, formatRelative } from "../../lib/format";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { useResource } from "../../lib/use-resource";
import { HeaderActions } from "../workspace/header-actions";
import { useWorkspace } from "../workspace/workspace-context";
import { RuleDialog } from "./rule-dialog";
import { MATCH_LABELS, type UpdateRule, newRuleDraft, ruleCoverage, ruleDraft, ruleSubject } from "./rules";
import { deleteRule, fetchRules } from "./updates-api";

// `/update-rules`: the blocked updates, and those approved early for
// policies that wait. Only users who may block updates on every device open
// it.
export function UpdateRulesPage() {
  const confirmAction = useConfirmation();
  const { authorizedFetch } = useWorkspace();
  const load = useCallback(() => fetchRules(authorizedFetch), [authorizedFetch]);
  const { data, error, setData } = useResource(load, "The rules could not be loaded.");
  const [dialog, setDialog] = useState<{ rule: UpdateRule | null } | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const open = (rule: UpdateRule | null, button: HTMLElement) => {
    opener.current = button;
    setDialog({ rule });
  };

  const saved = (rule: UpdateRule) =>
    setData((current) => (current.some((entry) => entry.id === rule.id) ? current.map((entry) => (entry.id === rule.id ? rule : entry)) : [...current, rule]));

  const remove = async (rule: UpdateRule) => {
    const after = rule.action === "block" ? "Policies may install it from their next run on." : "Policies that wait hold it back again until it has been out long enough.";
    if (!(await confirmAction("Delete rule", `Delete the rule for “${ruleSubject(rule)}”? ${after}`))) return;
    setBusyId(rule.id);
    setActionError(null);
    try {
      await deleteRule(authorizedFetch, rule.id);
      setData((current) => current.filter((entry) => entry.id !== rule.id));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The rule could not be deleted."));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <>
      {actionError && (
        <div className="error-banner" role="alert">
          <CircleAlert size={17} aria-hidden="true" /><span>{actionError}</span>
          <button onClick={() => setActionError(null)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      )}
      <HeaderActions>
        <button type="button" className="primary-button" onClick={(event) => open(null, event.currentTarget)} aria-haspopup="dialog"><Plus size={16} /> New rule</button>
      </HeaderActions>
      <section className="panel">
        <p className="field-help">
          A blocked update stays off the devices its rule covers, whatever policy or bulk install runs, and shows as blocked rather than pending. An update approved early is installed at once by policies that wait for updates to be out for a while. A device with both keeps the update blocked.
        </p>
        {!data ? (
          error
            ? <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
            : <p role="status" className="field-help"><LoaderCircle size={16} className="spin" /> Loading rules…</p>
        ) : data.length === 0 ? (
          <div className="empty-state">
            <Ban size={22} aria-hidden="true" />
            <strong>No rules yet</strong>
            <span>Block an update that causes trouble, here or from a device’s Updates tab, and install the rest as usual.</span>
          </div>
        ) : (
          <table className="data-table update-rules" aria-label="Update rules">
            <thead><tr><th scope="col">Update</th><th scope="col">Rule</th><th scope="col">Devices</th><th scope="col">Note</th><th scope="col">Last changed</th><th scope="col"><span className="sr-only">Actions</span></th></tr></thead>
            <tbody>
              {data.map((rule) => (
                <tr key={rule.id}>
                  <td>
                    <strong>{rule.pattern}</strong>
                    <span>{MATCH_LABELS[rule.match]}{rule.match === "package" && ` · ${rule.version ? `version ${rule.version}` : "every version"}`}</span>
                  </td>
                  <td><span className={`badge ${rule.action === "block" ? "badge-warn" : "badge-muted"}`}>{rule.action === "block" ? "Blocked" : "Approved early"}</span></td>
                  <td>{ruleCoverage(rule)}</td>
                  <td>{rule.note || "—"}</td>
                  <td title={formatDateTime(rule.updated_at)}>{formatRelative(rule.updated_at)}{rule.updated_by && <span>{rule.updated_by}</span>}</td>
                  <td className="row-actions">
                    <button type="button" className="row-button" onClick={(event) => open(rule, event.currentTarget)} aria-haspopup="dialog" aria-label={`Edit the rule for ${ruleSubject(rule)}`} title="Edit rule"><Pencil size={16} /></button>
                    <button type="button" className="row-button danger" disabled={busyId === rule.id} onClick={() => void remove(rule)} aria-label={`Delete the rule for ${ruleSubject(rule)}`} title="Delete rule">{busyId === rule.id ? <LoaderCircle size={16} className="spin" /> : <Trash2 size={16} />}</button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>
      {dialog && <RuleDialog rule={dialog.rule} initial={dialog.rule ? ruleDraft(dialog.rule) : newRuleDraft()} returnFocus={opener} onClose={() => setDialog(null)} onSaved={saved} />}
    </>
  );
}
