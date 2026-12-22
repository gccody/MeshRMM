import { CircleAlert, ExternalLink, Hand, Image as ImageIcon, LifeBuoy, LoaderCircle, Monitor, RefreshCw, Undo2, X, CheckCheck } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useId, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { formatDateTime, formatRelative } from "../../lib/format";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { ModalDialog } from "../../lib/modal-dialog";
import { useNow } from "../../lib/use-now";
import { useResource } from "../../lib/use-resource";
import type { Agent } from "../agents/types";
import { useDevice } from "../agents/use-devices";
import { remotePagePath } from "../remote/links";
import { RemoteNotices, useConnectFlow } from "../session/connect-flow";
import { HeaderActions } from "../workspace/header-actions";
import { useWorkspace } from "../workspace/workspace-context";
import { type Step, fetchRequest, fetchRequests, fetchScreenshot, takeStep } from "./help-requests-api";
import { type HelpRequest, STATUS_LABELS, STATUS_TONES, applyRequest, approval, excerpt, hasEnded, queueOrder } from "./model";
import { useHelpEvents, useHelpQueue } from "./use-help-feed";
import "./help-requests.css";

// `/help-requests`: what devices' users ask for from the tray. The queue is
// kept current by the event socket; `?request=<id>` opens one, as links in
// notifications do, and `?view=ended` lists the ones that are over.
export function HelpRequestsPage() {
  const { help, actionErrors, reportActionError } = useWorkspace();
  const [searchParams, setSearchParams] = useSearchParams();
  const opened = searchParams.get("request");
  const ended = searchParams.get("view") === "ended";
  const opener = useRef<HTMLElement | null>(null);
  const { connect, dialog } = useConnectFlow();
  const [version, setVersion] = useState(0);

  const show = (change: { request?: string | null; ended?: boolean }) => setSearchParams((current) => {
    const next = new URLSearchParams(current);
    if (change.request !== undefined) {
      if (change.request) next.set("request", change.request);
      else next.delete("request");
    }
    if (change.ended !== undefined) {
      if (change.ended) next.set("view", "ended");
      else next.delete("view");
    }
    return next;
  }, { replace: true });
  const reload = () => {
    if (ended) setVersion((current) => current + 1);
    else void help.reload();
  };
  const open = (request: HelpRequest, button: HTMLElement) => {
    opener.current = button;
    show({ request: request.id });
  };

  return (
    <>
      <HeaderActions>
        <button type="button" className="icon-button" onClick={reload} aria-label="Refresh" title="Refresh"><RefreshCw size={16} /></button>
      </HeaderActions>
      {actionErrors.remote && (
        <div className="error-banner" role="alert">
          <CircleAlert size={17} aria-hidden="true" /><span>{actionErrors.remote}</span>
          <button onClick={() => reportActionError("remote", null)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      )}
      <RemoteNotices />
      <section className="panel">
        <div className="table-toolbar">
          <div className="segmented" role="group" aria-label="Requests">
            <button type="button" aria-pressed={!ended} onClick={() => show({ ended: false })}>Queue</button>
            <button type="button" aria-pressed={ended} onClick={() => show({ ended: true })}>Ended</button>
          </div>
        </div>
        {ended ? <EndedRequests key={version} onOpen={open} onRetry={reload} /> : <Queue onOpen={open} onRetry={reload} />}
      </section>
      {opened && <RequestDialog key={opened} id={opened} returnFocus={opener} onClose={() => show({ request: null })} onConnect={connect} />}
      {dialog}
    </>
  );
}

type ListProps = { onOpen: (request: HelpRequest, opener: HTMLElement) => void; onRetry: () => void };

function Queue(props: ListProps) {
  const { help } = useWorkspace();
  const { requests, error } = useHelpQueue(help);
  return <Requests {...props} requests={requests && queueOrder(requests)} error={error} empty="Nobody is waiting for help" detail="When someone asks for help from MeshRMM’s icon on a device, the request appears here." />;
}

function EndedRequests(props: ListProps) {
  const { authorizedFetch } = useWorkspace();
  const load = useCallback(() => fetchRequests(authorizedFetch, true), [authorizedFetch]);
  const { data, error, reload, setData } = useResource(load, "The help requests could not be loaded.");
  useHelpEvents((event) => {
    if (event.type === "help_request") setData((current) => applyRequest(current, event.request, true));
    else reload();
  });
  return <Requests {...props} requests={data} error={error} empty="No requests have ended yet" detail="Closed and cancelled requests are kept here for a year." />;
}

function Requests({ requests, error, empty, detail, onOpen, onRetry }: ListProps & {
  requests: HelpRequest[] | null;
  error: string | null;
  empty: string;
  detail: string;
}) {
  const now = useNow(30_000);
  if (!requests) {
    return error
      ? <div className="empty-state"><CircleAlert size={22} aria-hidden="true" /><strong>{error}</strong><button type="button" className="secondary-button" onClick={onRetry}><RefreshCw size={16} /> Try again</button></div>
      : <div className="empty-state"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading help requests…</strong></div>;
  }
  if (!requests.length) return <div className="empty-state"><LifeBuoy size={22} aria-hidden="true" /><strong>{empty}</strong><span>{detail}</span></div>;
  return (
    <>
      {error && <p className="table-message form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>}
      <table className="data-table help-table" aria-label="Help requests">
        <thead><tr><th scope="col">Request</th><th scope="col">From</th><th scope="col">Asked</th><th scope="col">State</th></tr></thead>
        <tbody>
          {requests.map((request) => (
            <tr key={request.id}>
              <td>
                <button type="button" className="link-button" aria-haspopup="dialog" onClick={(event) => onOpen(request, event.currentTarget)}>{excerpt(request.message)}</button>
                {request.has_screenshot && <span><ImageIcon size={13} aria-hidden="true" /> With a screenshot</span>}
              </td>
              <td><strong>{request.user_name}</strong><span>{request.device_name} · {request.company_name ?? "No company"}</span></td>
              <td><time dateTime={new Date(request.asked_at).toISOString()} title={formatDateTime(request.asked_at)}>{formatRelative(request.asked_at, now)}</time></td>
              <td><RequestState request={request} /></td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}

function RequestState({ request }: { request: HelpRequest }) {
  const who = request.status === "claimed" ? request.claimed_by : request.status === "closed" ? request.closed_by : null;
  return (
    <>
      <span className={`run-pill run-pill-${STATUS_TONES[request.status]}`}>{STATUS_LABELS[request.status]}</span>
      {who && <span>by {who}</span>}
    </>
  );
}

// One request: the whole message, its screenshot on demand, and what the
// technician can do with it.
function RequestDialog({ id, returnFocus, onClose, onConnect }: {
  id: string;
  returnFocus: React.RefObject<HTMLElement | null>;
  onClose: () => void;
  onConnect: (agent: Agent, background: boolean, helpRequestId?: string) => void;
}) {
  const { account, authorizedFetch, can, help, inventory } = useWorkspace();
  const titleId = useId();
  const load = useCallback(() => fetchRequest(authorizedFetch, id), [authorizedFetch, id]);
  const { data: request, error, reload, setData } = useResource(load, "The help request could not be loaded.");
  const [busy, setBusy] = useState<Step | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const agent = useDevice(inventory.devices, request?.device_id ?? "");
  const now = useNow(15_000);
  useHelpEvents((event) => {
    if (event.type === "help_requests_resync") reload();
    else if (event.request.id === id) setData(() => event.request);
  });

  const step = async (next: Step) => {
    if (next === "close" && request && !window.confirm(`Close ${request.user_name}’s request? They are told, and a session started from it ends.`)) return;
    setBusy(next);
    setProblem(null);
    try {
      const changed = await takeStep(authorizedFetch, id, next);
      setData(() => changed);
      // The event socket does this too, where there is one.
      help.handle({ type: "help_request", request: changed });
    } catch (failure) {
      if (failure instanceof AuthenticationRequired) return;
      setProblem(errorText(failure, "The request could not be changed."));
      // Someone else may have been faster.
      reload();
    } finally {
      setBusy(null);
    }
  };

  const canRespond = can("help_requests.respond");
  const given = request ? approval(request, account.user.id, now) : "none";
  const button = (next: Step, icon: ReactNode, text: string, className = "secondary-button") => (
    <button type="button" className={className} disabled={busy !== null} onClick={() => void step(next)}>
      {busy === next ? <LoaderCircle size={15} className="spin" /> : icon} {text}
    </button>
  );
  return (
    <ModalDialog className="dialog role-modal help-dialog" labelledBy={titleId} onClose={onClose} returnFocus={returnFocus}>
      <button type="button" className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id={titleId}>{request ? `${request.user_name} asks for help` : "Help request"}</h2>
      {!request ? (
        error
          ? <p className="form-error" role="alert"><CircleAlert size={16} aria-hidden="true" />{error}</p>
          : <p role="status" className="field-help"><LoaderCircle size={16} className="spin" /> Loading the request…</p>
      ) : (
        <>
          <p className="help-message">{request.message}</p>
          <dl className="detail-list">
            <div className="detail-row"><dt>Device</dt><dd><span>{can("devices.view") ? <Link to={`/device?id=${encodeURIComponent(request.device_id)}`}>{request.device_name}</Link> : request.device_name} · {request.company_name ?? "No company"}{agent && !agent.connected && " · offline"}</span></dd></div>
            <div className="detail-row"><dt>Asked</dt><dd><span>{formatDateTime(request.asked_at)}{request.received_at - request.asked_at > 60_000 && `, received ${formatDateTime(request.received_at)}`}</span></dd></div>
            <div className="detail-row"><dt>State</dt><dd><span><RequestState request={request} /></span>{request.ended_at !== null && <span>{formatDateTime(request.ended_at)}</span>}</dd></div>
          </dl>
          {request.has_screenshot && <Screenshot request={request} />}
          {given !== "none" && can("sessions.connect") && (
            <p className="field-help">{given === "given"
              ? `${request.user_name} is not asked again when you connect, until ${formatDateTime(request.approval_until)}, they sign out or the request closes. They see that you are connected.`
              : "They asked more than 8 hours ago, so connecting follows the device’s approval setting again."}</p>
          )}
          {problem && <p role="alert" className="dialog-error">{problem}</p>}
          {!hasEnded(request) && (
            <div className="dialog-actions">
              {canRespond && button("close", <CheckCheck size={15} />, "Close request")}
              {canRespond && request.status === "claimed" && button("release", <Undo2 size={15} />, "Put back")}
              {canRespond && request.status === "open" && button("claim", <Hand size={15} />, "Claim", "primary-button")}
              {given !== "none" && can("sessions.connect") && agent && <>
                <a className={`secondary-button${agent.connected ? "" : " disabled"}`} aria-disabled={!agent.connected} href={agent.connected ? remotePagePath(agent.id, false, given === "given" ? id : undefined) : undefined} target="_blank" rel="noreferrer">
                  Connect in a tab <ExternalLink size={14} aria-hidden="true" />
                </a>
                <button type="button" className="primary-button" disabled={!agent.connected} title={agent.connected ? undefined : "The device is offline"} onClick={() => { onClose(); onConnect(agent, false, given === "given" ? id : undefined); }}>
                  <Monitor size={15} aria-hidden="true" /> Connect
                </button>
              </>}
            </div>
          )}
        </>
      )}
    </ModalDialog>
  );
}

// The user's screen as they sent it, loaded only when asked for: each look
// is recorded.
function Screenshot({ request }: { request: HelpRequest }) {
  const { authorizedFetch, can } = useWorkspace();
  const [url, setUrl] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => () => {
    if (url) URL.revokeObjectURL(url);
  }, [url]);

  if (!can("help_requests.screenshots")) return <p className="field-help">There is a screenshot, which you may not see.</p>;
  if (url) return <a href={url} target="_blank" rel="noreferrer" title="Open it full size"><img className="help-screenshot" src={url} alt={`${request.user_name}’s screen when they asked`} /></a>;
  const load = async () => {
    setBusy(true);
    setError(null);
    try {
      setUrl(URL.createObjectURL(await fetchScreenshot(authorizedFetch, request.id)));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The screenshot could not be loaded."));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="help-screenshot-ask">
      <button type="button" className="secondary-button" disabled={busy} onClick={() => void load()}>{busy ? <LoaderCircle size={15} className="spin" /> : <ImageIcon size={15} />} Show the screenshot</button>
      <span className="field-help">The audit log records who looks.</span>
      {error && <p role="alert" className="dialog-error">{error}</p>}
    </div>
  );
}
