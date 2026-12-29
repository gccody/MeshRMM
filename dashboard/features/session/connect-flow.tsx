import { type ReactNode, useCallback, useState } from "react";
import { useDevice } from "../agents/use-devices";
import { useWorkspace } from "../workspace/workspace-context";
import { ConnectionReasonModal } from "./connection-reason-modal";
import type { RemoteTarget } from "./use-remote-handoff";
import { ViewerLaunchNotice } from "./viewer-launch-notice";

// Connecting to a device from any page: straight away, or, where the
// device's user must approve connections, after asking for a reason.
// `dialog` is that question, for the page to show while it's asked. A
// session that answers a claimed help request needs neither.
export function useConnectFlow(): { connect: (agent: RemoteTarget, background: boolean, helpRequestId?: string) => void; dialog: ReactNode } {
  const { account, remote } = useWorkspace();
  const [pending, setPending] = useState<{ agent: RemoteTarget; background: boolean } | null>(null);
  const approval = account.connection_approval;
  const { connect: handOff } = remote;
  const connect = useCallback((agent: RemoteTarget, background: boolean, helpRequestId?: string) => {
    if (helpRequestId) void handOff(agent, background, "", helpRequestId);
    else if (approval) setPending({ agent, background });
    else void handOff(agent, background);
  }, [approval, handOff]);
  const dialog = pending && (
    <ConnectionReasonModal
      agentName={pending.agent.name}
      background={pending.background}
      onCancel={() => setPending(null)}
      onConnect={(reason) => {
        setPending(null);
        void handOff(pending.agent, pending.background, reason);
      }}
    />
  );
  return { connect, dialog };
}

// How the last connection went: a session closed, or the viewer launching.
// The Quick Support page gives `supportTarget`, which finds its computers.
export function RemoteNotices({ supportTarget }: { supportTarget?: (id: string) => RemoteTarget | undefined }) {
  const { remote, inventory, can } = useWorkspace();
  const { launch } = remote;
  const device = useDevice(inventory.devices, launch?.agentId ?? "");
  const target = launch && (supportTarget ? supportTarget(launch.agentId) : device);
  const allowed = launch?.support ? can("sessions.quick_support")
    : can("sessions.connect") && (!launch?.background || (can("sessions.control") && can("sessions.connect_background")));
  return (
    <>
      {remote.sessionNotice && <div className="session-notice" role="status">{remote.sessionNotice}</div>}
      {launch && allowed && launch.support === (supportTarget !== undefined) && (
        <ViewerLaunchNotice
          key={launch.attempt}
          launch={launch}
          offline={inventory.connection === "offline" || !target?.connected}
          onRetry={() => remote.retryLaunch(supportTarget ?? ((id) => inventory.devices.get(id)))}
          onDismiss={remote.dismissLaunch}
        />
      )}
    </>
  );
}
