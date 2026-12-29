import { CircleAlert, CircleCheck } from "lucide-react";
import { type FormEvent, useState } from "react";
import { asSentence } from "../../lib/http";
import { ListField, LockedNote, TextField } from "./fields";
import { type SettingName, type TurnState, changedOnly, defaultText, relayChanges, relayDraft } from "./model";
import { type FormProps, SaveRow, useSaving } from "./form-parts";

const SETTINGS: readonly SettingName[] = ["turn.enabled", "turn.host", "turn.public_ip", "turn.listen", "turn.relay_port_min", "turn.relay_port_max", "turn.blocked_peers", "remote.idle_timeout_seconds"];

export function RelayForm({ page, save }: FormProps) {
  const [draft, setDraft] = useState(() => relayDraft(page));
  const { busy, error, submit } = useSaving(save);
  const update = (change: Partial<typeof draft>) => setDraft((current) => ({ ...current, ...change }));
  const { locked } = page;
  const changes = changedOnly(relayChanges(draft), page);
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    void submit(changes);
  };
  return (
    <section className="management-panel">
      <div className="management-heading"><h2>Remote sessions</h2><p>Remote sessions connect directly where they can. Where they can&apos;t, this server relays them, over UDP port 3478 or the HTTPS port.</p></div>
      <Relay state={page.status.turn} />
      <form className="form-stack form-narrow" onSubmit={onSubmit}>
        <LockedNote sources={SETTINGS.flatMap((name) => locked[name] ?? [])} />
        <label className="checkbox-row">
          <input type="checkbox" checked={draft.enabled} onChange={(event) => update({ enabled: event.target.checked })} disabled={Boolean(locked["turn.enabled"])} />
          <span><strong>Relay sessions that can&apos;t connect directly</strong>Without it, devices behind strict firewalls can&apos;t be reached remotely.</span>
        </label>
        <TextField label="End a session after its viewer is gone for (minutes)" type="number" min={1} value={draft.idleMinutes} onChange={(idleMinutes) => update({ idleMinutes })} placeholder={defaultText(page, "remote.idle_timeout_seconds", 60)} disabled={Boolean(locked["remote.idle_timeout_seconds"])} />
        {draft.enabled && (
          <details>
            <summary>Relay network options</summary>
            <div className="form-stack">
              <TextField label="Relay host" value={draft.host} onChange={(host) => update({ host })} placeholder={page.status.public_url ? defaultText(page, "turn.host") : "The server's address"} disabled={Boolean(locked["turn.host"])} help="Set it when the server's address goes through a proxy, which doesn't carry UDP: a name or IPv4 address that leads straight here." />
              <TextField label="Public IPv4 address" value={draft.publicIp} onChange={(publicIp) => update({ publicIp })} placeholder="Looked up from the relay host" disabled={Boolean(locked["turn.public_ip"])} />
              <TextField label="Listen on" value={draft.listen} onChange={(listen) => update({ listen })} placeholder={defaultText(page, "turn.listen")} disabled={Boolean(locked["turn.listen"])} />
              <div className="server-pair">
                <div className="form-stack"><TextField label="First relay port" type="number" min={1} value={draft.portMin} onChange={(portMin) => update({ portMin })} placeholder={defaultText(page, "turn.relay_port_min")} disabled={Boolean(locked["turn.relay_port_min"])} /></div>
                <div className="form-stack"><TextField label="Last relay port" type="number" min={1} value={draft.portMax} onChange={(portMax) => update({ portMax })} placeholder={defaultText(page, "turn.relay_port_max")} disabled={Boolean(locked["turn.relay_port_max"])} /></div>
              </div>
              <small className="field-help">Each session takes two ports.</small>
              <ListField label="Never relay to" value={draft.blocked} onChange={(blocked) => update({ blocked })} disabled={Boolean(locked["turn.blocked_peers"])} help="Networks relays may not reach, one a line, such as 10.0.0.0/8. This machine itself is always off limits." />
            </div>
          </details>
        )}
        <SaveRow busy={busy} error={error} problem={null} changed={Object.keys(changes).length > 0} />
      </form>
    </section>
  );
}

function Relay({ state }: { state: TurnState }) {
  switch (state.state) {
    case "running":
      return <p className="server-state ok"><CircleCheck size={16} aria-hidden="true" /><span>Relaying at {state.host}, as {state.public_ip}: enough for {state.sessions} sessions at once</span></p>;
    case "failed":
      return <div className="error-banner" role="alert"><CircleAlert size={17} aria-hidden="true" /><span>Relaying doesn&apos;t work; the server tries again each minute. {asSentence(state.error)}</span></div>;
    case "needs_address":
      return <p className="field-help">Relaying starts once the server has an address.</p>;
    case "disabled":
      return null;
  }
}
