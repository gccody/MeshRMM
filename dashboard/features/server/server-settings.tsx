import { useConfirmation } from "../../lib/confirmation";
import { CircleAlert, LoaderCircle, RefreshCw, TriangleAlert, X } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useState } from "react";
import { useLocation, useNavigate } from "react-router";
import { formatDateTime } from "../../lib/format";
import { asSentence } from "../../lib/http";
import { useResource } from "../../lib/use-resource";
import { CategoryPage } from "../workspace/category-tabs";
import { useWorkspace } from "../workspace/workspace-context";
import { AddressForm } from "./address-form";
import { AuditOutputs } from "./audit-outputs";
import { BackupsForm } from "./backups-form";
import { type Save, formKey } from "./form-parts";
import { LimitsForm } from "./limits-form";
import { isWorking } from "./model";
import { RelayForm } from "./relay-form";
import { LOAD_FAILED, fetchServer, saveServer } from "./server-api";
import { SigningForms } from "./signing-forms";

const POLL_MS = 1000;
const WORKING_POLL_MS = 5000;
// A restart takes a few seconds, twice that when it takes settings back.
// Past this, the website is likelier to be somewhere else.
const SLOW_MS = 45_000;

const TABS = [
  { id: "address", label: "Address and HTTPS" },
  { id: "remote", label: "Remote sessions" },
  { id: "backups", label: "Backups" },
  { id: "audit", label: "Audit log" },
  { id: "signing", label: "Code signing" },
  { id: "limits", label: "Limits and logs" },
] as const;
type Tab = (typeof TABS)[number]["id"];

const tabFromHash = (hash: string): Tab => TABS.find((tab) => `#${tab.id}` === hash)?.id ?? "address";

type Restart = { since: number; publicUrl: string | null };

// How the server itself runs. Every change restarts it, which takes a few
// seconds and which remote sessions survive.
export default function ServerSettings() {
  const confirmAction = useConfirmation();
  const { authorizedFetch, refreshAccount } = useWorkspace();
  const load = useCallback(() => fetchServer(authorizedFetch), [authorizedFetch]);
  const { data, error, reload, setData } = useResource(load, LOAD_FAILED);
  const { hash } = useLocation();
  const navigate = useNavigate();
  const selected = tabFromHash(hash);
  const [restart, setRestart] = useState<Restart | null>(null);
  const [slow, setSlow] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [hiddenRefusal, setHiddenRefusal] = useState<number | null>(null);

  const save = useCallback<Save>(async (changes) => {
    if (!data) return;
    setNotice(null);
    let result = await saveServer(authorizedFetch, data.revision, changes, false);
    if (!result.saved) {
      if (!(await confirmAction("Save anyway", `${result.warnings.join("\n\n")}\n\nSave anyway?`, false))) return;
      result = await saveServer(authorizedFetch, data.revision, changes, true);
    }
    setSlow(false);
    setRestart({ since: data.status.started_at, publicUrl: result.public_url });
    // How it goes shows above the forms.
    window.scrollTo({ top: 0 });
  }, [authorizedFetch, data, confirmAction]);

  // Looks until the server that answers is another one than the one that
  // took the change.
  useEffect(() => {
    if (!restart) return;
    let cancelled = false;
    let timer = 0;
    const slowTimer = window.setTimeout(() => setSlow(true), SLOW_MS);
    const look = () => {
      timer = window.setTimeout(() => {
        fetchServer(authorizedFetch).then(
          (page) => {
            if (cancelled) return;
            if (page.status.started_at === restart.since) return look();
            setData(() => page);
            setRestart(null);
            // Refused settings say so themselves.
            if (!page.status.refused || page.status.refused.at < restart.since) setNotice("Saved. The server is using the new settings.");
            void refreshAccount().catch(() => {});
          },
          () => { if (!cancelled) look(); },
        );
      }, POLL_MS);
    };
    look();
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
      window.clearTimeout(slowTimer);
    };
  }, [authorizedFetch, refreshAccount, restart, setData]);

  // What the server is still working on shows once it's done.
  const working = data !== null && isWorking(data) && !restart;
  useEffect(() => {
    if (!working) return;
    let cancelled = false;
    const timer = window.setInterval(() => {
      fetchServer(authorizedFetch).then((page) => { if (!cancelled) setData(() => page); }, () => {});
    }, WORKING_POLL_MS);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [authorizedFetch, setData, working]);

  if (!data) {
    return (
      <section className="panel">
        {error
          ? <div className="empty-state"><CircleAlert size={22} aria-hidden="true" /><strong>{error}</strong><button type="button" className="secondary-button" onClick={reload}><RefreshCw size={16} /> Try again</button></div>
          : <div className="empty-state"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading the server&apos;s settings…</strong></div>}
      </section>
    );
  }

  const select = (tab: Tab) => {
    void navigate({ hash: tab }, { replace: true });
    setNotice(null);
  };
  const { public_url: publicUrl, refused } = data.status;
  const elsewhere = publicUrl !== null && publicUrl !== window.location.origin ? publicUrl : null;
  const props = { page: data, save };
  // Every form stays mounted, so unsaved edits survive switching.
  const panel = (id: Tab, content: ReactNode) => (
    <div id={`server-${id}`} role="tabpanel" aria-labelledby={`server-tab-${id}`} hidden={selected !== id} className="category-panel">{content}</div>
  );
  return (
    <>
      {refused && refused.at !== hiddenRefusal && (
        <div className="error-banner" role="alert">
          <CircleAlert size={17} aria-hidden="true" />
          <span>The server couldn&apos;t start with the settings saved {formatDateTime(refused.at)}, so it went back to the ones before. {asSentence(refused.error)}</span>
          <button onClick={() => setHiddenRefusal(refused.at)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      )}
      {restart && (
        <div className="notice-banner server-restarting" role="status">
          <LoaderCircle size={17} className="spin" aria-hidden="true" />
          <span>{slow
            ? <>The server hasn&apos;t answered at this address yet. {restart.publicUrl && <>Try <a href={`${restart.publicUrl}/server`}>{restart.publicUrl}</a>, or see</>}{!restart.publicUrl && "See"} the server&apos;s log.</>
            : "Saved. The server is restarting to use the new settings, which takes a few seconds. Remote sessions go on."}</span>
        </div>
      )}
      {!restart && notice && <p role="status" className="form-notice server-notice">{notice}</p>}
      {!restart && elsewhere && (
        <div className="notice-banner"><TriangleAlert size={17} aria-hidden="true" /><span>The server&apos;s address is <a href={`${elsewhere}/server`}>{elsewhere}</a>. Use it instead of this one once it works; passkeys and single sign-on work only there.</span></div>
      )}
      <CategoryPage label="Server settings" idPrefix="server" tabs={TABS} selected={selected} onSelect={select}>
        <fieldset className="server-forms" disabled={restart !== null}>
          {panel("address", <AddressForm key={formKey(data, ["public_url", "tls", "http."])} {...props} />)}
          {panel("remote", <RelayForm key={formKey(data, ["turn.", "remote."])} {...props} />)}
          {panel("backups", <BackupsForm key={formKey(data, ["backups"])} {...props} />)}
          {panel("audit", <AuditOutputs key={formKey(data, ["audit_export."])} {...props} />)}
          {panel("signing", <SigningForms {...props} />)}
          {panel("limits", <LimitsForm key={formKey(data, ["toolbox.", "database.", "log."])} {...props} />)}
        </fieldset>
      </CategoryPage>
    </>
  );
}
