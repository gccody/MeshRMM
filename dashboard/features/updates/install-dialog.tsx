import { Download, LoaderCircle, ShieldAlert, X } from "lucide-react";
import { type FormEvent, type RefObject, useId, useState } from "react";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useWorkspace } from "../workspace/workspace-context";
import { DEFAULT_REBOOT_DELAY_MINUTES, NO_POSTPONE, type PendingUpdate, type RebootBehavior, type UpdateRun, rebootDelayProblem } from "./model";
import { RebootFields } from "./reboot-fields";
import { startInstall } from "./updates-api";

// Installs the chosen updates on one device, or all of them, and says when
// it may restart.
export function InstallDialog({ deviceId, deviceName, chosen, pending, returnFocus, onClose, onStarted }: {
  deviceId: string;
  deviceName: string;
  // The chosen updates; empty installs every pending update but the blocked.
  chosen: readonly PendingUpdate[];
  pending: readonly PendingUpdate[];
  returnFocus: RefObject<HTMLElement | null>;
  onClose: () => void;
  onStarted: (run: UpdateRun) => void;
}) {
  const { authorizedFetch } = useWorkspace();
  const titleId = useId();
  const [reboot, setReboot] = useState<RebootBehavior>("if_required");
  const [delay, setDelay] = useState(DEFAULT_REBOOT_DELAY_MINUTES);
  const [postpone, setPostpone] = useState(NO_POSTPONE);
  const [includeBlocked, setIncludeBlocked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const all = chosen.length === 0;
  const covered = all ? pending : chosen;
  const blocked = covered.filter((update) => update.blocked);
  const count = all && !includeBlocked ? covered.length - blocked.length : covered.length;
  // Chosen blocked updates install only when that is confirmed; among all of
  // them they stay out unless asked for.
  const unconfirmed = blocked.length > 0 && !includeBlocked && (!all || count === 0);
  const problem = reboot === "never" ? null : rebootDelayProblem(delay);
  const needsRestart = chosen.some((update) => update.reboot_required);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (problem || unconfirmed) return;
    setBusy(true);
    setError(null);
    try {
      onStarted(await startInstall(authorizedFetch, deviceId, {
        updateIds: chosen.map((update) => update.id),
        categories: [],
        reboot,
        rebootDelayMinutes: delay,
        postpone,
        includeBlocked,
      }));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The install could not be started."));
      setBusy(false);
    }
  };

  return (
    <ModalDialog className="dialog toolbox-modal" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{all && (count > 0 || !blocked.length) ? "Install every pending update" : all ? "Install blocked updates" : count === 1 ? "Install 1 update" : `Install ${count} updates`}</h2>
      <p>{deviceName} downloads and installs {all ? `its ${(count || blocked.length) === 1 ? "pending update" : `${count || blocked.length} pending updates`}` : count === 1 ? "it" : "them"} in the background, then looks for updates again. The Updates tab follows its progress.</p>
      {!all && (
        <ul className="install-chosen">
          {chosen.slice(0, 6).map((update) => <li key={update.id}>{update.title}</li>)}
          {chosen.length > 6 && <li className="more">and {chosen.length - 6} more</li>}
        </ul>
      )}
      <form onSubmit={(event) => void submit(event)}>
        <fieldset className="form-fields" disabled={busy}>
          {blocked.length > 0 && (
            <div className="blocked-choice">
              <p><ShieldAlert size={16} aria-hidden="true" /><span>{all ? `${blocked.length === 1 ? "1 update is" : `${blocked.length} updates are`} blocked on this device and ${blocked.length === 1 ? "stays" : "stay"} out:` : `${blocked.length === 1 ? "1 of them is" : `${blocked.length} of them are`} blocked on this device:`}</span></p>
              <ul>
                {blocked.slice(0, 6).map((update) => <li key={update.id}>{update.title}{update.blocked?.note && ` — ${update.blocked.note}`}</li>)}
                {blocked.length > 6 && <li className="more">and {blocked.length - 6} more</li>}
              </ul>
              <label className="checkbox-row">
                <input type="checkbox" checked={includeBlocked} onChange={(event) => setIncludeBlocked(event.target.checked)} />
                <span><strong>Install {blocked.length === 1 ? "it" : "them"} anyway</strong>The audit log records that you did.</span>
              </label>
            </div>
          )}
          <RebootFields name="install-reboot" reboot={reboot} delay={delay} postpone={postpone} onReboot={setReboot} onDelay={setDelay} onPostpone={setPostpone} />
          {needsRestart && reboot === "never" && <p className="field-help">Some of these updates need a restart to finish. The device shows a restart as pending until it gets one.</p>}
        </fieldset>
        {(error || problem) && <p role="alert" className="dialog-error">{error ?? problem}</p>}
        <div className="dialog-actions">
          <button type="button" className="secondary-button" onClick={onClose}>Cancel</button>
          <button className="primary-button" disabled={busy || problem !== null || unconfirmed}>
            {busy ? <LoaderCircle size={16} className="spin" /> : <Download size={16} />} Install
          </button>
        </div>
      </form>
    </ModalDialog>
  );
}
