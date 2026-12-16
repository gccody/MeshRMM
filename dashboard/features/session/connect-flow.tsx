import { type ReactNode, useCallback, useState } from "react";
import type { Agent } from "../agents/types";
import { useWorkspace } from "../workspace/workspace-context";
import { ConnectionReasonModal } from "./connection-reason-modal";
import { ViewerLaunchNotice } from "./viewer-launch-notice";

// Connecting to a device from any page: straight away, or, where the
// device's user must approve connections, after asking for a reason.
// `dialog` is that question, for the page to show while it's asked.
export function useConnectFlow(): { connect: (agent: Agent, background: boolean) => void; dialog: ReactNode } {
  const { account, remote } = useWorkspace();
  const [pending, setPending] = useState<{ agent: Agent; background: boolean } | null>(null);
  const approval = account.connection_approval;
  const { connect: handOff } = remote;
  const connect = useCallback((agent: Agent, background: boolean) => {
    if (approval) setPending({ agent, background });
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
export function RemoteNotices() {
  const { remote, inventory } = useWorkspace();
  return (
    <>
      {remote.sessionNotice && <div className="session-notice" role="status">{remote.sessionNotice}</div>}
      {remote.launch && <ViewerLaunchNotice key={remote.launch.attempt} launch={remote.launch} offline={inventory.connection === "offline"} onRetry={() => remote.retryLaunch((id) => inventory.devices.get(id))} onDismiss={remote.dismissLaunch} />}
    </>
  );
}
