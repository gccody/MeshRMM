import { CircleAlert, Eye, EyeOff, LoaderCircle, RefreshCw, ShieldOff, TriangleAlert } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { formatDateTime, formatRelative } from "../../lib/format";
import type { Agent } from "../agents/types";
import { useWorkspace } from "../workspace/workspace-context";
import {
  type AntivirusProduct,
  type DevicePosture,
  ENCRYPTION_LABELS,
  type Firewall,
  type RecoveryKeyInfo,
  type VolumeEncryption,
  antivirusState,
  countsAsEncrypted,
  definitionsAgeDays,
  firewallSummary,
  protects,
  recoveryKeyState,
} from "./model";
import { fetchPosture, requestCheck, revealRecoveryKey } from "./security-api";
import "./security.css";

// How often a requested check looks for the device's answer, and for how
// long. A posture that didn't change isn't stored again, so the wait ends
// quietly.
const CHECK_POLL_MS = 3_000;
const CHECK_PATIENCE_MS = 60_000;

// A device's security posture: its antivirus, firewall, disk encryption with
// the recovery keys it reported, Secure Boot and local administrators.
export function DeviceSecurity({ agent }: { agent: Agent }) {
  const { authorizedFetch } = useWorkspace();
  // undefined while loading; null until the device reports.
  const [posture, setPosture] = useState<DevicePosture | null | undefined>(undefined);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [, setTick] = useState(0);
  const mounted = useRef(true);

  const load = useCallback(async () => {
    try {
      const loaded = await fetchPosture(authorizedFetch, agent.id);
      if (!mounted.current) return null;
      setPosture(loaded);
      setError(null);
      return loaded;
    } catch (failure) {
      if (mounted.current && !(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The device’s security could not be loaded."));
      return null;
    }
  }, [authorizedFetch, agent.id]);

  useEffect(() => {
    mounted.current = true;
    fetchPosture(authorizedFetch, agent.id).then(
      (loaded) => {
        if (!mounted.current) return;
        setPosture(loaded);
        setError(null);
      },
      (failure: unknown) => {
        if (mounted.current && !(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The device’s security could not be loaded."));
      },
    );
    return () => {
      mounted.current = false;
    };
  }, [authorizedFetch, agent.id]);

  // "Checked 3 minutes ago" stays current.
  useEffect(() => {
    const timer = window.setInterval(() => setTick((tick) => tick + 1), 30_000);
    return () => window.clearInterval(timer);
  }, []);

  const check = async () => {
    setNotice(null);
    setChecking(true);
    const before = posture?.received_at ?? null;
    try {
      await requestCheck(authorizedFetch, agent.id);
    } catch (failure) {
      setChecking(false);
      if (!(failure instanceof AuthenticationRequired)) setNotice(errorText(failure, "The device could not be asked to check its security."));
      return;
    }
    const deadline = Date.now() + CHECK_PATIENCE_MS;
    while (mounted.current && Date.now() < deadline) {
      await new Promise((resolve) => window.setTimeout(resolve, CHECK_POLL_MS));
      const loaded = await load();
      if (loaded && loaded.received_at !== before) {
        setChecking(false);
        setNotice("The device reported a change.");
        return;
      }
    }
    if (!mounted.current) return;
    setChecking(false);
    setNotice(before === null
      ? "The device hasn’t reported yet. It may still be checking; refresh the page in a minute."
      : "Nothing changed since the last check.");
  };

  return (
    <section className="system-info" aria-label="Security">
      <div className="system-bar">
        <p className="status-line">
          {posture
            ? <span title={`Checked ${formatDateTime(posture.collected_at)} by the device’s clock`}>Last changed {formatRelative(posture.received_at)}</span>
            : <span>Not reported yet</span>}
        </p>
        <button
          type="button"
          className="secondary-button"
          onClick={() => void check()}
          disabled={!agent.connected || checking}
          title={agent.connected ? "Ask the device to check its security now" : "The device is offline"}
        >
          <RefreshCw size={15} aria-hidden="true" className={checking ? "spin" : undefined} />
          {checking ? "Checking…" : "Check now"}
        </button>
        {notice && <p className="system-notice" role="status">{notice}</p>}
      </div>
      {error && <div className="error-banner" role="alert"><CircleAlert size={16} aria-hidden="true" /><span>{error}</span></div>}
      {posture === undefined ? (
        !error && <div className="empty-state compact"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading…</strong></div>
      ) : posture === null ? (
        <div className="empty-state compact">
          <ShieldOff size={22} aria-hidden="true" />
          <strong>Nothing reported yet</strong>
          <span>{agent.connected
            ? "The device checks its security within a few minutes of starting, and every 15 minutes. Check now asks for it at once."
            : "The device reports its security when it next connects."}</span>
        </div>
      ) : <PostureView agent={agent} posture={posture} />}
    </section>
  );
}

function PostureView({ agent, posture }: { agent: Agent; posture: DevicePosture }) {
  return (
    <>
      {posture.problems.length > 0 && (
        <details className="system-problems">
          <summary><TriangleAlert size={15} aria-hidden="true" />{posture.problems.length === 1 ? "1 part couldn’t be checked" : `${posture.problems.length} parts couldn’t be checked`}</summary>
          <ul>{posture.problems.map((problem, index) => <li key={`${index}-${problem}`}>{problem}</li>)}</ul>
        </details>
      )}
      <div className="fact-grid">
        <Card title="Firewall">
          {posture.firewall ? <FirewallFacts firewall={posture.firewall} /> : <Unread />}
        </Card>
        <Card title="Secure Boot">
          <p>{posture.secure_boot === null ? <span className="field-help">Not reported.</span> : posture.secure_boot ? <span className="badge badge-good">On</span> : <span className="badge badge-warn">Off</span>}</p>
        </Card>
        <Card title="Local administrators">
          {posture.local_administrators === null ? <Unread /> : posture.local_administrators.length
            ? <ul className="security-list">{posture.local_administrators.map((name) => <li key={name} className="mono">{name}</li>)}</ul>
            : <p className="field-help">None.</p>}
        </Card>
      </div>

      <section className="panel">
        <div className="panel-header"><div><h2>Antivirus</h2></div></div>
        {posture.antivirus === null ? <p className="table-message field-help">The antivirus couldn’t be checked.</p>
          : posture.antivirus.length === 0 ? <p className="table-message"><span className="badge badge-warn">None installed</span></p>
          : <AntivirusTable products={posture.antivirus} />}
      </section>

      <section className="panel">
        <div className="panel-header"><div><h2>Disk encryption</h2></div></div>
        {posture.encryption === null ? <p className="table-message field-help">Disk encryption couldn’t be checked.</p>
          : posture.encryption.length === 0 ? <p className="table-message field-help">No fixed volumes were reported.</p>
          : <EncryptionTable volumes={posture.encryption} keys={posture.recovery_keys} />}
      </section>

      {posture.recovery_keys.length > 0 && <RecoveryKeys agent={agent} keys={posture.recovery_keys} />}
    </>
  );
}

function Card({ title, children }: { title: string; children: ReactNode }) {
  return <section className="fact-card"><h3>{title}</h3>{children}</section>;
}

const Unread = () => <p className="field-help">Couldn’t be checked.</p>;

function FirewallFacts({ firewall }: { firewall: Firewall }) {
  const summary = firewallSummary(firewall);
  return (
    <dl>
      {firewall.product && <div><dt>Firewall</dt><dd>{firewall.product}</dd></div>}
      {firewall.profiles.length > 1 ? firewall.profiles.map((profile) => (
        <div key={profile.name}><dt>{profile.name}</dt><dd>{profile.enabled ? <span className="badge badge-good">On</span> : <span className="badge badge-warn">Off</span>}</dd></div>
      )) : <div><dt>State</dt><dd>{summary === "On" ? <span className="badge badge-good">On</span> : <span className="badge badge-warn">{summary}</span>}</dd></div>}
    </dl>
  );
}

function AntivirusTable({ products }: { products: AntivirusProduct[] }) {
  return (
    <div className="table-scroll">
      <table className="data-table">
        <thead><tr><th scope="col">Product</th><th scope="col">State</th><th scope="col">Definitions</th><th scope="col">Updated</th></tr></thead>
        <tbody>
          {products.map((product) => {
            const age = product.definitions_updated_at_unix_ms === null ? null : definitionsAgeDays(product.definitions_updated_at_unix_ms);
            return (
              <tr key={product.name}>
                <td><strong>{product.name}</strong></td>
                <td>{protects(product) ? <span className="badge badge-good">{antivirusState(product)}</span> : <span className="badge badge-warn">{antivirusState(product)}</span>}</td>
                <td className="mono">
                  {product.definitions_version ?? "—"}
                  {product.definitions_up_to_date === false && <span className="badge badge-warn">Out of date</span>}
                </td>
                <td>{product.definitions_updated_at_unix_ms === null ? "—" : (
                  <span title={formatDateTime(product.definitions_updated_at_unix_ms)}>{age === 0 ? "Today" : age === 1 ? "1 day ago" : `${age} days ago`}</span>
                )}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function EncryptionTable({ volumes, keys }: { volumes: VolumeEncryption[]; keys: RecoveryKeyInfo[] }) {
  return (
    <div className="table-scroll">
      <table className="data-table">
        <thead><tr><th scope="col">Volume</th><th scope="col">State</th><th scope="col">Method</th><th scope="col">Recovery key</th></tr></thead>
        <tbody>
          {volumes.map((volume) => {
            const recovery = recoveryKeyState(volume, keys);
            return (
              <tr key={volume.volume}>
                <td className="mono">{volume.volume}{volume.system && <span className="badge badge-muted">System</span>}</td>
                <td>{countsAsEncrypted(volume.status) ? <span className="badge badge-good">{ENCRYPTION_LABELS[volume.status]}</span> : <span className="badge badge-warn">{ENCRYPTION_LABELS[volume.status]}</span>}</td>
                <td>{volume.method ?? "—"}</td>
                <td>{recovery === null ? "—" : recovery.escrowed ? <span className="badge badge-good">{recovery.text}</span> : <span className="field-help">{recovery.text}</span>}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function RecoveryKeys({ agent, keys }: { agent: Agent; keys: RecoveryKeyInfo[] }) {
  const { can } = useWorkspace();
  const canReveal = can("recovery_keys.reveal");
  return (
    <section className="panel">
      <div className="panel-header">
        <div>
          <h2>Recovery keys</h2>
          <p className="field-help">Encrypted on the server. {canReveal ? "Each reveal is recorded in the audit log." : "Revealing one needs the recovery_keys.reveal permission."}</p>
        </div>
      </div>
      <div className="table-scroll">
        <table className="data-table security-keys">
          <thead><tr><th scope="col">Volume</th><th scope="col">Key</th><th scope="col">First reported</th><th scope="col">State</th></tr></thead>
          <tbody>
            {keys.map((key) => <RecoveryKeyRow key={key.key_id} agent={agent} recoveryKey={key} canReveal={canReveal} />)}
          </tbody>
        </table>
      </div>
    </section>
  );
}

function RecoveryKeyRow({ agent, recoveryKey, canReveal }: { agent: Agent; recoveryKey: RecoveryKeyInfo; canReveal: boolean }) {
  const { authorizedFetch } = useWorkspace();
  const [revealed, setRevealed] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const reveal = async () => {
    if (revealed !== null) {
      setRevealed(null);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      setRevealed((await revealRecoveryKey(authorizedFetch, agent.id, recoveryKey.key_id)).key);
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The recovery key could not be revealed."));
    } finally {
      setBusy(false);
    }
  };

  return (
    <tr className={recoveryKey.removed_at === null ? undefined : "muted-row"}>
      <td className="mono">{recoveryKey.volume}</td>
      <td>
        <span className="mono">{recoveryKey.key_id}</span>
        {revealed !== null && <code className="field-secret recovery-key">{revealed}</code>}
        {canReveal && (
          <button type="button" className="link-button" disabled={busy} onClick={() => void reveal()} aria-label={revealed === null ? `Reveal the recovery key for ${recoveryKey.volume}` : `Hide the recovery key for ${recoveryKey.volume}`}>
            {busy ? <LoaderCircle size={14} className="spin" aria-hidden="true" /> : revealed === null ? <Eye size={14} aria-hidden="true" /> : <EyeOff size={14} aria-hidden="true" />}
            {revealed === null ? "Reveal" : "Hide"}
          </button>
        )}
        {error && <span className="error-text" role="alert">{error}</span>}
      </td>
      <td>{formatDateTime(recoveryKey.first_reported_at)}</td>
      <td>{recoveryKey.removed_at === null ? "In use" : `Removed ${formatDateTime(recoveryKey.removed_at)}`}</td>
    </tr>
  );
}
