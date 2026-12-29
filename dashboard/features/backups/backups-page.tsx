import { CircleAlert, DatabaseBackup, LoaderCircle, RefreshCw, X } from "lucide-react";
import { type FormEvent, useCallback, useEffect, useMemo, useState } from "react";
import { Link } from "react-router";
import { formatDateTime, formatRelative } from "../../lib/format";
import { AuthenticationRequired, errorText } from "../../lib/http";
import { useResource } from "../../lib/use-resource";
import { timeZones } from "../automation/model";
import { FREQUENCY_LABELS, type Frequency, MAX_DAY_OF_MONTH, WEEKDAY_NAMES, describeFrequency, formatSize } from "../reports/model";
import { ZoneSelect } from "../reports/scope-fields";
import { HeaderActions } from "../workspace/header-actions";
import { VIEW_PATHS } from "../workspace/views";
import { useWorkspace } from "../workspace/workspace-context";
import { backUpNow, fetchBackups, saveBackupSettings } from "./backups-api";
import { type BackupRun, type Backups, RUN_LABELS, backupDraft, backupDraftProblem, backupInput, describeTrigger } from "./model";
import "./backups.css";

// How often the page looks again while a backup is made, and otherwise.
const RUNNING_POLL_MS = 1500;
const POLL_MS = 60_000;
const LOAD_FAILED = "The backups could not be loaded.";
const FREQUENCIES = Object.keys(FREQUENCY_LABELS) as Frequency[];

// `/backups`: how the server's own backups stand, backing up now, their
// schedule and the latest ones.
export function BackupsPage() {
  const { authorizedFetch } = useWorkspace();
  const load = useCallback(() => fetchBackups(authorizedFetch), [authorizedFetch]);
  const { data, error, reads, reload } = useResource(load, LOAD_FAILED);
  const [starting, setStarting] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  const running = Boolean(data?.running);
  useEffect(() => {
    if (!reads) return;
    const timer = window.setTimeout(reload, running ? RUNNING_POLL_MS : POLL_MS);
    return () => window.clearTimeout(timer);
  }, [reads, reload, running]);

  const start = async () => {
    setStarting(true);
    setActionError(null);
    try {
      await backUpNow(authorizedFetch);
      reload();
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setActionError(errorText(failure, "The backup could not be started."));
    } finally {
      setStarting(false);
    }
  };

  if (!data) {
    return (
      <section className="panel">
        {error
          ? <div className="empty-state"><CircleAlert size={22} aria-hidden="true" /><strong>{error}</strong><button type="button" className="secondary-button" onClick={reload}><RefreshCw size={16} /> Try again</button></div>
          : <div className="empty-state"><LoaderCircle size={22} className="spin" aria-hidden="true" /><strong>Loading backups…</strong></div>}
      </section>
    );
  }
  if (data.standing === "not_configured") return <NotConfigured />;
  return (
    <>
      <HeaderActions>
        <button type="button" className="primary-button" disabled={starting || running} onClick={() => void start()}>
          {starting || running ? <LoaderCircle size={16} className="spin" /> : <DatabaseBackup size={16} />} {running ? "Backing up…" : "Back up now"}
        </button>
      </HeaderActions>
      {actionError && (
        <div className="error-banner" role="alert">
          <CircleAlert size={17} aria-hidden="true" /><span>{actionError}</span>
          <button onClick={() => setActionError(null)} aria-label="Dismiss"><X size={16} /></button>
        </div>
      )}
      {error && <div className="error-banner" role="alert"><CircleAlert size={17} aria-hidden="true" /><span>{error}</span></div>}
      <Status backups={data} />
      <BackupSettingsForm backups={data} onSaved={reload} />
      <section className="backup-runs" aria-labelledby="backup-runs-title">
        <h2 id="backup-runs-title">Latest backups</h2>
        <div className="panel">
          {data.runs.length === 0
            ? <div className="empty-state"><DatabaseBackup size={22} aria-hidden="true" /><strong>No backups yet</strong><span>{data.settings.next_run_at === null ? "Back up now, or turn on the schedule." : `The first one is made ${formatDateTime(data.settings.next_run_at)}.`}</span></div>
            : <RunsTable runs={data.runs} />}
        </div>
      </section>
    </>
  );
}

function NotConfigured() {
  const { can } = useWorkspace();
  return (
    <section className="panel">
      <div className="empty-state">
        <DatabaseBackup size={22} aria-hidden="true" />
        <strong>This server isn&apos;t backed up</strong>
        <span>{can("server.manage") ? "Choose where backups go and which passphrase encrypts them. Then set when they're made here." : "Someone who may change the server's settings turns backups on, on the Server page. Then their schedule is set here."}</span>
        {can("server.manage") && <Link className="primary-button" to={`${VIEW_PATHS.server}#backups`}>Turn on backups</Link>}
      </div>
    </section>
  );
}

function Status({ backups }: { backups: Backups }) {
  const { can } = useWorkspace();
  const { last_success: last, runs, settings, standing } = backups;
  const problem = standing === "failed" ? `The last backup failed: ${runs[0]?.error ?? "unknown error"}`
    : standing === "overdue" ? "Backups are overdue: none has succeeded since the last one was due."
    : null;
  return (
    <>
      {problem && <div className="error-banner" role="alert"><CircleAlert size={17} aria-hidden="true" /><span>{problem}</span></div>}
      <section className="panel backup-status" aria-label="Status">
        <dl>
          <div>
            <dt>Last good backup</dt>
            <dd>{last
              ? <><strong title={formatDateTime(last.finished_at)}>{formatRelative(last.finished_at)}</strong><span>{formatDateTime(last.finished_at)} · {formatSize(last.size_bytes)}</span></>
              : <strong>None yet</strong>}</dd>
          </div>
          <div>
            <dt>Next backup</dt>
            <dd>{settings.next_run_at !== null
              ? <><strong>{formatDateTime(settings.next_run_at)}</strong><span>{describeFrequency(settings)}</span></>
              : <strong>{settings.enabled ? "Soon" : "The schedule is off"}</strong>}</dd>
          </div>
          <div>
            <dt>Kept in</dt>
            <dd>{backups.destinations.map((destination) => <strong key={destination}>{destination}</strong>)}<span>Encrypted{can("server.manage") && <> · <Link to={`${VIEW_PATHS.server}#backups`}>Change</Link></>}</span></dd>
          </div>
        </dl>
      </section>
    </>
  );
}

function RunsTable({ runs }: { runs: readonly BackupRun[] }) {
  return (
    <table className="data-table" aria-labelledby="backup-runs-title">
      <thead>
        <tr>
          <th scope="col">Finished</th>
          <th scope="col">File</th>
          <th scope="col">Size</th>
          <th scope="col">Result</th>
        </tr>
      </thead>
      <tbody>
        {runs.map((run) => (
          <tr key={run.id}>
            <td><strong title={formatDateTime(run.finished_at)}>{formatDateTime(run.finished_at)}</strong><span>{describeTrigger(run)}</span></td>
            <td className="backup-name">{run.name ?? "None"}</td>
            <td>{formatSize(run.size_bytes)}</td>
            <td><span className={`run-pill ${run.status === "succeeded" ? "run-pill-success" : "run-pill-problem"}`}>{RUN_LABELS[run.status]}</span>{run.error && <span>{run.error}</span>}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function BackupSettingsForm({ backups, onSaved }: { backups: Backups; onSaved: () => void }) {
  const { authorizedFetch } = useWorkspace();
  const zones = useMemo(() => timeZones(Intl.supportedValuesOf("timeZone")), []);
  // The edits, until they are saved: the page's reloads don't touch them.
  const [edited, setEdited] = useState<ReturnType<typeof backupDraft> | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const draft = edited ?? backupDraft(backups.settings);
  const problem = backupDraftProblem(draft, backups.max_retention_days);
  const update = (change: Partial<typeof draft>) => setEdited({ ...draft, ...change });

  const save = async (event: FormEvent) => {
    event.preventDefault();
    if (problem) return;
    setBusy(true);
    setError(null);
    try {
      await saveBackupSettings(authorizedFetch, backupInput(draft));
      setEdited(null);
      onSaved();
    } catch (failure) {
      if (!(failure instanceof AuthenticationRequired)) setError(errorText(failure, "The backup settings could not be saved."));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="panel backup-settings" aria-labelledby="backup-settings-title">
      <h2 id="backup-settings-title">Schedule</h2>
      <form onSubmit={(event) => void save(event)}>
        <fieldset className="form-stack" disabled={busy}>
          <label className="checkbox-row">
            <input type="checkbox" checked={draft.enabled} onChange={(event) => update({ enabled: event.target.checked })} />
            <span><strong>Back up on a schedule</strong>While it&apos;s off, only Back up now and the command line make backups, and nobody is told that they are overdue.</span>
          </label>
          <div className="backup-fields">
            <label htmlFor="backup-frequency">Runs
              <select id="backup-frequency" value={draft.frequency} onChange={(event) => update({ frequency: event.target.value as Frequency })}>
                {FREQUENCIES.map((frequency) => <option key={frequency} value={frequency}>{FREQUENCY_LABELS[frequency]}</option>)}
              </select>
            </label>
            {draft.frequency === "weekly" && (
              <label htmlFor="backup-weekday">On
                <select id="backup-weekday" value={draft.weekday} onChange={(event) => update({ weekday: Number(event.target.value) })}>
                  {WEEKDAY_NAMES.map((day, index) => <option key={day} value={index + 1}>{day}</option>)}
                </select>
              </label>
            )}
            {draft.frequency === "monthly" && (
              <label htmlFor="backup-day">On day
                <input id="backup-day" type="number" inputMode="numeric" min={1} max={MAX_DAY_OF_MONTH} step={1} required value={draft.dayOfMonth} onChange={(event) => update({ dayOfMonth: event.target.value })} />
              </label>
            )}
            <label htmlFor="backup-time">At<input id="backup-time" type="time" required value={draft.time} onChange={(event) => update({ time: event.target.value.slice(0, 5) })} /></label>
            <ZoneSelect id="backup-zone" zones={zones} value={draft.timeZone} onChange={(timeZone) => update({ timeZone })} />
            <label htmlFor="backup-retention">Keep backups for
              <span className="input-with-unit">
                <input id="backup-retention" type="number" inputMode="numeric" min={1} max={backups.max_retention_days} step={1} required value={draft.retentionDays} onChange={(event) => update({ retentionDays: event.target.value })} aria-describedby="backup-retention-help" />
                <span aria-hidden="true">days</span>
              </span>
            </label>
          </div>
          <small id="backup-retention-help" className="field-help">Older ones are deleted after each backup that succeeds. The newest three always stay.</small>
          <fieldset className="choice-list picker-list">
            <legend>When backups fail or are overdue, tell</legend>
            {backups.channels.map((channel) => (
              <label key={channel.id}>
                <input
                  type="checkbox"
                  checked={draft.channelIds.includes(channel.id)}
                  onChange={(event) => update({ channelIds: event.target.checked ? [...draft.channelIds, channel.id] : draft.channelIds.filter((id) => id !== channel.id) })}
                />
                <span><strong>{channel.name}</strong>{channel.enabled ? "" : "This channel is off."}</span>
              </label>
            ))}
            <p className="field-help">{backups.email_configured
              ? "With no channel chosen, or only ones that are off, every administrator gets an email."
              : "With no channel chosen, every administrator would get an email, but email isn't set up on this server. Until it is, choose a channel, or nobody is told."}</p>
          </fieldset>
        </fieldset>
        {(error || problem) && <p role="alert" className="form-error">{error ?? problem}</p>}
        <div className="backup-actions">
          <button className="primary-button" disabled={busy || edited === null || problem !== null}>{busy && <LoaderCircle size={16} className="spin" />} Save</button>
          {edited && <button type="button" className="secondary-button" disabled={busy} onClick={() => { setEdited(null); setError(null); }}>Cancel</button>}
        </div>
      </form>
    </section>
  );
}
