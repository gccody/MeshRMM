import { CircleAlert, Copy, Eye, EyeOff, LoaderCircle, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useId, useState } from "react";
import { Link } from "react-router";
import { formatDateTime, formatRelative } from "../../lib/format";
import { AuthenticationRequired, RequestError, errorText } from "../../lib/http";
import { useNow } from "../../lib/use-now";
import { useResource } from "../../lib/use-resource";
import { useWorkspace } from "../workspace/workspace-context";
import { fetchDeviceStatus, revealPassword, rotatePassword } from "./local-admin-api";
import { type DeviceStatus, OUTCOME_LABELS, REASON_LABELS, type Revealed, accountName, stateText } from "./model";

// How long a revealed password stays on screen.
const SHOWN_MS = 60_000;

function When({ at, now }: { at: number; now: number }) {
  return <time dateTime={new Date(at).toISOString()} title={formatDateTime(at)}>{formatRelative(at, now)}</time>;
}

// The passwords a reveal showed, hidden again after a minute.
function RevealedPasswords({ revealed, onHide }: { revealed: Revealed; onHide: () => void }) {
  const [copied, setCopied] = useState<string | null>(null);
  useEffect(() => {
    const timer = setTimeout(onHide, SHOWN_MS);
    return () => clearTimeout(timer);
  }, [onHide]);
  const copy = (rotationId: string, password: string) => {
    void navigator.clipboard?.writeText(password).then(() => setCopied(rotationId), () => {});
  };
  return (
    <div className="laps-revealed">
      {revealed.in_doubt && (
        <p className="field-help" role="status">
          <CircleAlert size={14} aria-hidden="true" /> The device hasn’t confirmed its new password, so it has one of these. Try the current one first.
        </p>
      )}
      <dl className="custom-field-list">
        {revealed.passwords.map((password) => (
          <div key={password.rotation_id} className="custom-field-row">
            <dt>{password.state === "current" ? "Password" : "Unconfirmed new password"}{password.account && <span className="notes-meta"> for {password.account}</span>}</dt>
            <dd>
              <div className="custom-field-value">
                <code className="laps-password" translate="no" spellCheck={false}>{password.password}</code>
                <button type="button" className="link-button" onClick={() => copy(password.rotation_id, password.password)}>
                  <Copy size={14} aria-hidden="true" />{copied === password.rotation_id ? "Copied" : "Copy"}
                </button>
              </div>
            </dd>
          </div>
        ))}
      </dl>
      <p className="field-help">
        {revealed.rotate_at !== null ? `It will be rotated ${formatDateTime(revealed.rotate_at)}, as its policy rotates passwords after a reveal. ` : ""}
        <button type="button" className="link-button" onClick={onHide}><EyeOff size={14} aria-hidden="true" />Hide</button>
      </p>
    </div>
  );
}

type Loaded = DeviceStatus | "unreachable";
const skip = () => new Promise<Loaded>(() => {});

// The device page's "Local admin password" section: which account a policy
// manages, when its password was set and will be rotated, a rotation in
// flight, and its history; with a way to reveal and to rotate it now.
export function LocalAdminSection({ deviceId }: { deviceId: string }) {
  const { authorizedFetch, can } = useWorkspace();
  const titleId = useId();
  const canReveal = can("local_admin_passwords.reveal");
  const visible = canReveal || can("local_admin_passwords.manage");
  const now = useNow(30_000);
  const load = useCallback(async (): Promise<Loaded> => {
    try {
      return await fetchDeviceStatus(authorizedFetch, deviceId);
    } catch (failure) {
      // No role of the user's reaches the device's company.
      if (failure instanceof RequestError && (failure.status === 404 || failure.status === 403)) return "unreachable";
      throw failure;
    }
  }, [authorizedFetch, deviceId]);
  const { data, error, reload, setData } = useResource(visible ? load : skip, "The local admin password could not be loaded.");
  const [busy, setBusy] = useState<"reveal" | "rotate" | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [revealed, setRevealed] = useState<Revealed | null>(null);
  const hide = useCallback(() => setRevealed(null), []);

  if (!visible || data === "unreachable") return null;

  const act = async (kind: "reveal" | "rotate") => {
    if (kind === "rotate" && !window.confirm("Give this device’s local administrator a new password now? The current one stops working once the device sets it.")) return;
    setBusy(kind);
    setActionError(null);
    try {
      if (kind === "reveal") {
        setRevealed(await revealPassword(authorizedFetch, deviceId));
        reload();
      } else {
        setRevealed(null);
        const status = await rotatePassword(authorizedFetch, deviceId);
        setData(() => status);
      }
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, kind === "reveal" ? "The password could not be revealed." : "The password could not be rotated."));
    } finally {
      setBusy(null);
    }
  };

  const status = data ?? null;
  const state = status ? stateText(status, now) : null;
  const account = status ? accountName(status) : null;
  const canRotate = status?.managed && status.pending?.state !== "sent";
  const hasSomething = status && (status.has_password || status.pending !== null);
  return (
    <section className="device-notes custom-fields" aria-labelledby={titleId}>
      <div className="device-alerts-heading">
        <h3 id={titleId}>Local admin password</h3>
        {status && <button type="button" className="link-button" onClick={reload}>Refresh</button>}
        {status && canReveal && hasSomething && !revealed && (
          <button type="button" className="link-button" disabled={busy !== null} onClick={() => void act("reveal")}>
            {busy === "reveal" ? <LoaderCircle size={14} className="spin" aria-hidden="true" /> : <Eye size={14} aria-hidden="true" />}Reveal
          </button>
        )}
        {canRotate && (
          <button type="button" className="link-button" disabled={busy !== null} onClick={() => void act("rotate")}>
            {busy === "rotate" ? <LoaderCircle size={14} className="spin" aria-hidden="true" /> : <RefreshCw size={14} aria-hidden="true" />}Rotate now
          </button>
        )}
      </div>
      {actionError && <p role="alert" className="installer-error">{actionError}</p>}
      {!status ? (
        error
          ? <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
          : <p className="field-help" role="status"><LoaderCircle size={16} className="spin" /> Loading…</p>
      ) : (
        <>
          {state && <p className="field-help" role="status">{state}</p>}
          {(status.managed || status.has_password) && (
            <dl className="custom-field-list">
              {account && <div className="custom-field-row"><dt>Account</dt><dd>{account}</dd></div>}
              {status.policy && (
                <div className="custom-field-row">
                  <dt>Policy</dt>
                  <dd>{can("local_admin_passwords.manage") ? <Link to="/local-admin-passwords">{status.policy.name}</Link> : status.policy.name}</dd>
                </div>
              )}
              {status.set_at !== null && <div className="custom-field-row"><dt>Last rotated</dt><dd><When at={status.set_at} now={now} /></dd></div>}
              {status.managed && status.next_rotation_at !== null && (
                <div className="custom-field-row"><dt>Next rotation</dt><dd>{status.next_rotation_at <= now ? "When the device next connects" : <When at={status.next_rotation_at} now={now} />}</dd></div>
              )}
            </dl>
          )}
          {revealed && <RevealedPasswords revealed={revealed} onHide={hide} />}
          {status.history.length > 0 && (
            <details className="laps-history">
              <summary>Rotation history</summary>
              <table className="data-table" aria-label="Rotation history">
                <thead><tr><th scope="col">Started</th><th scope="col">Why</th><th scope="col">Outcome</th></tr></thead>
                <tbody>
                  {status.history.map((rotation) => (
                    <tr key={rotation.id}>
                      <td><When at={rotation.started_at} now={now} />{rotation.attempts > 1 && <span>{rotation.attempts} attempts</span>}</td>
                      <td>{REASON_LABELS[rotation.reason]}{rotation.requested_by && <span>by {rotation.requested_by.name}</span>}</td>
                      <td>{OUTCOME_LABELS[rotation.outcome]}{rotation.error && <span>{rotation.error}</span>}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </details>
          )}
        </>
      )}
    </section>
  );
}
