import { type FormEvent, useState } from "react";
import { Link } from "react-router";
import { VIEW_PATHS } from "../workspace/views";
import { useWorkspace } from "../workspace/workspace-context";
import { LockedNote, SecretField, TextField } from "./fields";
import { MIN_PASSPHRASE_LENGTH, backupsChanges, backupsDraft, backupsProblem, changedOnly } from "./model";
import { type FormProps, SaveRow, useSaving } from "./form-parts";

export function BackupsForm({ page, save }: FormProps) {
  const { can } = useWorkspace();
  const [draft, setDraft] = useState(() => backupsDraft(page));
  const { busy, error, submit } = useSaving(save);
  const update = (change: Partial<typeof draft>) => setDraft((current) => ({ ...current, ...change }));
  const locked = page.locked.backups;
  const changes = changedOnly(backupsChanges(draft), page);
  const problem = backupsProblem(draft);
  // Unticking it on a server without backups changes nothing.
  const changed = Object.keys(changes).length > 0 || (draft.enabled && problem !== null);
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!problem) void submit(changes);
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>Backups</h2><p>Encrypted copies of everything on this server.{can("backups.manage") && <> When they run is on the <Link to={VIEW_PATHS.backups}>Backups page</Link>.</>}</p></div>
      <form className="form-stack form-narrow" onSubmit={onSubmit}>
        <LockedNote sources={locked ? [locked] : []} />
        <fieldset className="form-stack" disabled={Boolean(locked)}>
          <label className="checkbox-row">
            <input type="checkbox" checked={draft.enabled} onChange={(event) => update({ enabled: event.target.checked })} />
            <span><strong>Back up this server</strong>Keep the copies somewhere other than this machine, so they outlast it.</span>
          </label>
          {draft.enabled && (
            <>
              <label className="checkbox-row">
                <input type="checkbox" checked={draft.toBucket} onChange={(event) => update({ toBucket: event.target.checked })} />
                <span><strong>To an S3 bucket</strong>Amazon S3 and services like it, such as Backblaze B2 or MinIO.</span>
              </label>
              {draft.toBucket && (
                <div className="form-stack server-nested">
                  <TextField label="Bucket" value={draft.bucket} onChange={(bucket) => update({ bucket })} />
                  <TextField label="Endpoint" value={draft.endpoint} onChange={(endpoint) => update({ endpoint })} placeholder="https://s3.example.com" help="Leave empty for Amazon S3." />
                  <TextField label="Region" value={draft.region} onChange={(region) => update({ region })} placeholder="us-east-1" />
                  <TextField label="Folder (optional)" value={draft.prefix} onChange={(prefix) => update({ prefix })} />
                  <TextField label="Access key ID" value={draft.accessKeyId} onChange={(accessKeyId) => update({ accessKeyId })} />
                  <SecretField label="Secret access key" value={draft.secret} onChange={(secret) => update({ secret })} />
                </div>
              )}
              <label className="checkbox-row">
                <input type="checkbox" checked={draft.toDirectory} onChange={(event) => update({ toDirectory: event.target.checked })} />
                <span><strong>To a folder on the server</strong>Best a network share or another disk. With Docker, a volume mounted in the container.</span>
              </label>
              {draft.toDirectory && <div className="form-stack server-nested"><TextField label="Folder" value={draft.directory} onChange={(directory) => update({ directory })} placeholder="/srv/backups" /></div>}
              <SecretField label="Passphrase" value={draft.passphrase} onChange={(passphrase) => update({ passphrase })} help={`At least ${MIN_PASSPHRASE_LENGTH} characters. Keep it somewhere safe outside this server: without it, nobody can restore a backup.`} />
            </>
          )}
        </fieldset>
        <SaveRow busy={busy} error={error} problem={problem} changed={changed && !locked} />
      </form>
    </section>
  );
}
