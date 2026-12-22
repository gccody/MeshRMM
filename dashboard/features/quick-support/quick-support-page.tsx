import { Check, ChevronDown, CircleAlert, Copy, ExternalLink, LifeBuoy, LoaderCircle, Monitor, MonitorCheck, Plus, X } from "lucide-react";
import { type FormEvent, useState } from "react";
import { Link } from "react-router";
import { formatDateTime } from "../../lib/format";
import { AuthenticationRequired, errorText, expectJson, expectOk, jsonBody } from "../../lib/http";
import { useNow } from "../../lib/use-now";
import { usePopover } from "../../lib/use-popover";
import { useCompanies } from "../agents/use-devices";
import { useSession } from "../auth/session";
import { canEverywhere } from "../auth/types";
import { supportRemotePath } from "../remote/links";
import { RemoteNotices, useConnectFlow } from "../session/connect-flow";
import type { RemoteTarget } from "../session/use-remote-handoff";
import { VIEW_PATHS } from "../workspace/views";
import { useWorkspace } from "../workspace/workspace-context";
import { type CreatedSupport, type SupportComputer, type SupportSession, groupedCode, supportName, supportState, timeLeft } from "./model";
import { useSupportSessions } from "./use-support-sessions";
import "./quick-support.css";

const target = (session: SupportSession): RemoteTarget => ({
  id: session.id,
  name: supportName(session),
  connected: session.computer?.online ?? false,
  support: true,
});

// Quick Support: codes for people at computers that aren't enrolled, and
// the support sessions that came of them.
export function QuickSupportPage() {
  const { instance } = useSession();
  const { can, authorizedFetch } = useWorkspace();
  const enabled = instance?.quick_support ?? false;
  const { sessions, error: loadError, refresh } = useSupportSessions(authorizedFetch, enabled);
  const { connect, dialog } = useConnectFlow();
  // The codes given since this page opened; the server doesn't keep them.
  const [codes, setCodes] = useState<ReadonlyMap<string, CreatedSupport>>(new Map());
  const [actionError, setActionError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const now = useNow(10_000);

  const act = async (session: SupportSession, request: () => Promise<Response>, fallback: string) => {
    setBusyId(session.id);
    setActionError(null);
    try {
      await expectOk(await request(), fallback);
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, fallback));
    }
    await refresh();
    setBusyId(null);
  };

  const end = (session: SupportSession) => {
    if (session.computer && !window.confirm("End this support session? The program on the other computer closes and removes itself.")) return;
    void act(session, () => authorizedFetch(`/v1/quick-support/${encodeURIComponent(session.id)}`, { method: "DELETE" }), "The support session could not be ended.");
  };
  const offer = (session: SupportSession) =>
    void act(session, () => authorizedFetch(`/v1/quick-support/${encodeURIComponent(session.id)}/enrollment`, { method: "POST" }), "The person could not be asked.");

  if (!enabled) {
    return (
      <div className="empty-state">
        <LifeBuoy size={22} aria-hidden="true" />
        <strong>Quick Support is turned off</strong>
        <span>It lets technicians help someone at a computer that isn’t enrolled, with a one-time code. An administrator can turn it on in the settings.</span>
        {can("settings.manage") && <Link className="secondary-button" to={VIEW_PATHS.settings}>Open Settings</Link>}
      </div>
    );
  }

  const error = actionError ?? loadError;
  return (
    <>
      <RemoteNotices supportTarget={(id) => {
        const session = sessions?.find((candidate) => candidate.id === id);
        return session && target(session);
      }} />
      {error && (
        <div className="error-banner" role="alert">
          <CircleAlert size={16} aria-hidden="true" /><span>{error}</span>
          {actionError && <button type="button" onClick={() => setActionError(null)} aria-label="Dismiss"><X size={16} /></button>}
        </div>
      )}
      {can("sessions.quick_support") && (
        <NewCode onCreated={(created) => {
          setCodes((current) => new Map(current).set(created.id, created));
          void refresh();
        }} />
      )}
      {!sessions ? (
        !error && <div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading support sessions…</strong></div>
      ) : sessions.length === 0 ? (
        <div className="empty-state compact">
          <LifeBuoy size={22} aria-hidden="true" />
          <strong>No support sessions</strong>
          <span>Create a code and read it out, or send its link, to the person who needs help.</span>
        </div>
      ) : (
        <ul className="support-list" aria-label="Support sessions">
          {sessions.map((session) => (
            <SessionCard
              key={session.id}
              session={session}
              code={codes.get(session.id)}
              now={now}
              busy={busyId === session.id}
              onApp={() => connect(target(session), false)}
              onOffer={() => offer(session)}
              onEnd={() => end(session)}
            />
          ))}
        </ul>
      )}
      {dialog}
    </>
  );
}

function NewCode({ onCreated }: { onCreated: (created: CreatedSupport) => void }) {
  const { account, authorizedFetch, inventory } = useWorkspace();
  const companies = useCompanies(inventory.devices);
  const everywhere = canEverywhere(account, "sessions.quick_support");
  const [companyId, setCompanyId] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const response = await authorizedFetch("/v1/quick-support", jsonBody({ company_id: companyId || null }));
      onCreated(await expectJson<CreatedSupport>(response, "The code could not be created."));
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The code could not be created."));
    } finally {
      setBusy(false);
    }
  };

  return (
    <form className="panel support-new" onSubmit={(event) => void submit(event)}>
      <div>
        <h2>Help someone</h2>
        <p>A code works once, for 15 minutes. They type it into the support program from this server’s <strong>/support</strong> page.</p>
      </div>
      {companies.length > 0 && (
        <label htmlFor="support-company">Company
          <select id="support-company" required={!everywhere} value={companyId} onChange={(event) => setCompanyId(event.target.value)}>
            <option value="" disabled={!everywhere}>{everywhere ? "No company" : "Choose a company"}</option>
            {companies.map((company) => <option key={company.id} value={company.id}>{company.name}</option>)}
          </select>
        </label>
      )}
      <button className="primary-button" disabled={busy}>{busy ? <LoaderCircle size={16} className="spin" /> : <Plus size={16} />} Create a code</button>
      {error && <p className="form-error" role="alert">{error}</p>}
    </form>
  );
}

function SessionCard({ session, code, now, busy, onApp, onOffer, onEnd }: {
  session: SupportSession;
  code: CreatedSupport | undefined;
  now: number;
  busy: boolean;
  onApp: () => void;
  onOffer: () => void;
  onEnd: () => void;
}) {
  const { can } = useWorkspace();
  const { computer } = session;
  const state = supportState(session);
  const mayOffer = computer !== null && session.mine && can("devices.enroll");
  return (
    <li className="panel support-session">
      <header>
        <h2>{supportName(session)}</h2>
        <span className={`badge ${state.badge}`}>{state.label}</span>
        {computer?.elevated && <span className="badge badge-warn" title="The person allowed administrator access, through a service that is removed when the session ends.">Administrator access</span>}
        <span className="support-meta">
          {session.company ? `${session.company.name} · ` : ""}{session.mine ? "Your code" : session.technician} · {computer ? `ends in ${timeLeft(session.expires_at, now)} at the latest` : `expires in ${timeLeft(session.expires_at, now)}`}
        </span>
      </header>
      {computer
        ? <ComputerDetails computer={computer} />
        : code ? <CodeDetails code={code} /> : <p className="support-meta">Nobody has used the code yet. It was shown only when it was created, on {formatDateTime(session.created_at)}.</p>}
      {computer?.enrollment && <p className="support-enrollment" role="status">{ENROLLMENT_TEXT[computer.enrollment]}</p>}
      <div className="support-actions">
        {computer && session.mine && <ConnectMenu session={session} onApp={onApp} />}
        {mayOffer && computer.enrollment !== "accepted" && (
          <button type="button" className="secondary-button" disabled={busy || !computer.online || computer.enrollment === "offered"} onClick={onOffer} title="Asks the person whether to install the Agent, so the computer becomes one of your devices">
            <MonitorCheck size={15} aria-hidden="true" />Keep this computer managed…
          </button>
        )}
        <button type="button" className="danger-button" disabled={busy} onClick={onEnd}>{computer ? "End session" : "Cancel code"}</button>
      </div>
    </li>
  );
}

const ENROLLMENT_TEXT: Record<NonNullable<SupportComputer["enrollment"]>, string> = {
  offered: "Waiting for the person to agree to keep the computer managed.",
  accepted: "The person agreed. The computer appears under Devices once an administrator there approves the installation.",
  declined: "The person doesn’t want the computer managed.",
};

function CodeDetails({ code }: { code: CreatedSupport }) {
  return (
    <div className="support-code">
      <CopyValue label="Code" value={groupedCode(code.code)} large />
      <CopyValue label="Link, with the code in it" value={code.link} />
    </div>
  );
}

function CopyValue({ label, value, large = false }: { label: string; value: string; large?: boolean }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    await navigator.clipboard.writeText(value);
    setCopied(true);
  };
  return (
    <div>
      <span className="support-meta">{label}</span>
      <code className={large ? "support-code-value" : undefined}>{value}</code>
      <button type="button" className="icon-button" onClick={() => void copy()} aria-label={copied ? `${label} copied` : `Copy ${label.toLowerCase()}`} title={copied ? "Copied" : "Copy"}>{copied ? <Check size={15} /> : <Copy size={15} />}</button>
    </div>
  );
}

function ComputerDetails({ computer }: { computer: SupportComputer }) {
  const reported = [computer.reported_name, computer.reported_user && `user ${computer.reported_user}`, computer.reported_system].filter(Boolean).join(" · ");
  return (
    <dl className="support-facts">
      <div>
        <dt>Check number</dt>
        <dd><strong className="support-code-value">{computer.check_number}</strong> <span>Ask the person to read theirs out. If it differs, someone else used the code: end the session.</span></dd>
      </div>
      <div><dt>Connects from</dt><dd>{computer.ip}</dd></div>
      <div>
        <dt>Says it is</dt>
        <dd>{reported || "Nothing"} <span className="badge badge-warn" title="The program on the other computer sends this, and anyone could have made it up.">Not verified</span></dd>
      </div>
    </dl>
  );
}

function ConnectMenu({ session, onApp }: { session: SupportSession; onApp: () => void }) {
  const { open, setOpen, close, container, trigger } = usePopover();
  const menuId = `support-connect-${session.id}`;
  const online = session.computer?.online ?? false;
  return (
    <div className="popover-anchor" ref={container}>
      <button ref={trigger} type="button" className="primary-button" disabled={!online} onClick={() => setOpen(!open)} aria-expanded={open} aria-controls={open ? menuId : undefined}>
        <Monitor size={15} aria-hidden="true" />Connect<ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && (
        <div id={menuId} className="popover menu" role="group" aria-label={`Connect to ${supportName(session)}`}>
          <button type="button" onClick={() => { close(); onApp(); }}><Monitor size={16} aria-hidden="true" />MeshRMM Remote app</button>
          <a href={supportRemotePath(session.id)} target="_blank" rel="noreferrer" onClick={close}>
            <Monitor size={16} aria-hidden="true" />This browser<ExternalLink size={13} className="menu-trailing" aria-hidden="true" />
          </a>
        </div>
      )}
    </div>
  );
}
