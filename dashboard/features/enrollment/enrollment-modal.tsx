import type { RefObject } from "react";
import { Download, LoaderCircle, Terminal, X } from "lucide-react";
import { Link } from "react-router";
import { CopyButton } from "../../lib/copy-button";
import { ModalDialog } from "../../lib/modal-dialog";
import { useNow } from "../../lib/use-now";
import { ConnectButton, type DeviceActions, devicePath } from "../agents/device-actions";
import { type Agent, type Company, hasBackgroundDesktop } from "../agents/types";
import { useDevice } from "../agents/use-devices";
import { VIEW_PATHS } from "../workspace/views";
import { useWorkspace } from "../workspace/workspace-context";
import { type AgentPlatform, isWindowsPlatform } from "./installer";
import { remainingTime } from "./progress";
import { useInstallerDownload } from "./use-installer-download";

type Props = {
  companies: readonly Company[];
  initialCompany: string;
  allowed: DeviceActions;
  onConnect: (agent: Agent, background: boolean) => void;
  onClose: () => void;
  returnFocus?: RefObject<HTMLElement | null>;
};

function MacPermissions() {
  return (
    <p className="field-help">
      For remote access, open <strong>System Settings → Privacy &amp; Security</strong> on the Mac.
      Allow MeshRMM Agent under <strong>Screen &amp; System Audio Recording</strong> and choose <strong>Quit &amp; Reopen</strong>.
      Then allow it under <strong>Accessibility</strong> (Device Control and Data Access on macOS 27).
    </p>
  );
}

export function EnrollmentModal({ companies, initialCompany, allowed, onConnect, onClose, returnFocus }: Props) {
  const { authorizedFetch, inventory } = useWorkspace();
  const installer = useInstallerDownload(authorizedFetch, initialCompany);
  const { platform, companyId, pending, isDownloading, error } = installer;
  // Only the reserved ID is evidence that this installation enrolled. The
  // inventory may have many devices with the same name, in any company.
  const agent = useDevice(inventory.devices, pending?.deviceId ?? "");
  const live = inventory.connection === "live";
  const online = agent?.connected && live;
  const actions = agent && hasBackgroundDesktop(agent) ? allowed : { ...allowed, connectBackground: false };
  const usesCommand = !isWindowsPlatform(platform);

  return (
    <ModalDialog className="dialog enrollment-modal" labelledBy="agent-title" onClose={onClose} returnFocus={returnFocus}>
      <button className="modal-close" onClick={onClose} aria-label="Close"><X size={19} /></button>
      <h2 id="agent-title">{online ? "Device connected" : "Add a device"}</h2>
      {online && agent ? (
        <>
          <p role="status"><strong>{agent.name}</strong> is online and ready to manage.</p>
          {agent.platform === "macos" && <MacPermissions />}
          <div className="dialog-actions">
            <button type="button" className="link-button" onClick={installer.clear}>Add another device</button>
            <Link className="secondary-button" to={devicePath(agent)}>Open device</Link>
            {(actions.connect || actions.connectBackground) && (
              <ConnectButton agent={agent} allowed={actions} stale={false} className="primary-button"
                onRemote={() => { onClose(); onConnect(agent, false); }}
                onRemoteBackground={() => { onClose(); onConnect(agent, true); }} />
            )}
          </div>
        </>
      ) : (
        <>
          <p>{usesCommand ? "Run the command in a terminal on the computer you want to manage." : "Run the installer on the computer you want to manage and approve the Windows prompt."}</p>
          <form onSubmit={(event) => void installer.download(event)}>
            <label>Operating system
              <select required value={platform} onChange={(event) => installer.changePlatform(event.target.value as AgentPlatform)}>
                <option value="windows-x64">Windows 10/11 (x64)</option>
                <option value="windows-arm64">Windows 11 (ARM64)</option>
                <option value="macos">macOS 12.3 or newer</option>
                <option value="linux">Linux (x64 or arm64, systemd)</option>
              </select>
            </label>
            {companies.length > 0 && (
              <label>Company<select value={companyId} onChange={(event) => installer.changeCompany(event.target.value)}>
                <option value="">No company</option>
                {companies.map((company) => <option key={company.id} value={company.id}>{company.name}</option>)}
              </select></label>
            )}
            {error && <div className="dialog-error" role="alert">{error}</div>}
            {pending ? (
              <EnrollmentProgress key={pending.deviceId} pending={pending} live={live} agent={agent} platform={platform} busy={isDownloading} />
            ) : (
              <>
                <p className="installer-secret-note">For one computer only. Use within 30 minutes.</p>
                <IssueButton command={usesCommand} busy={isDownloading} />
              </>
            )}
            {!pending && <p className="field-help">Installing on many computers through Group Policy, an MDM or a script? <Link to={VIEW_PATHS.deployment}>Create a deployment token</Link> instead.</p>}
          </form>
        </>
      )}
    </ModalDialog>
  );
}

// The countdown starts when the server answers and runs only while waiting.
function EnrollmentProgress({ pending, live, agent, platform, busy }: {
  pending: { command: string | null; expiresAt: number };
  live: boolean;
  agent?: Agent;
  platform: AgentPlatform;
  busy: boolean;
}) {
  const now = useNow(1000);
  const remaining = remainingTime(pending.expiresAt, now);
  return (
    <>
      {pending.command && remaining && (
        <div className="installer-command">
          <code>{pending.command}</code>
          <CopyButton value={pending.command} label="Copy command" />
        </div>
      )}
      {platform === "macos" && <MacPermissions />}
      <p className="job-preview" role="status">
        {!live ? "Reconnecting to the server to check for the device…"
          : agent ? <><strong>{agent.name}</strong> enrolled. Waiting for the Agent to come online.</>
          : remaining ? "Waiting for the device to enroll. You can close this window while setup runs."
          : "This authorization expired. To enroll a device, start again below."}
      </p>
      {remaining && <p className="installer-secret-note">For one computer only. Expires in <span role="timer">{remaining}</span>.</p>}
      <IssueButton command={Boolean(pending.command)} busy={busy} another active={Boolean(remaining)} />
    </>
  );
}

function IssueButton({ command, busy, another = false, active = false }: { command: boolean; busy: boolean; another?: boolean; active?: boolean }) {
  return (
    <button className={active ? "secondary-button modal-submit" : "primary-button modal-submit"} disabled={busy}>
      {busy ? <LoaderCircle size={16} className="spin" /> : command ? <Terminal size={16} /> : <Download size={16} />}
      {command
        ? busy ? "Creating command…" : another ? "Create another command" : "Create install command"
        : busy ? "Preparing installer…" : another ? "Download another installer" : "Download installer"}
    </button>
  );
}
